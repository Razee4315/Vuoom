//! Recording → project → preview/export orchestration, the engine glue.
//!
//! Ties the pieces together: capture + global input → auto-zoom plan + camera track →
//! composite → preview stream / GIF export. Frames stream to a disk-backed
//! [`FrameStore`] while recording, so clip length is bounded by disk, not RAM, and a
//! crashed session can be recovered on the next launch. See `docs/02-Architecture.md`.
//!
//! Runtime behaviour (capture/GPU/input) is verified by running on a real Windows machine;
//! CI verifies it compiles.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::audio::AudioChoice;
use crate::bundle;
use crate::camera::{CameraChoice, Decoded};
use crate::frame_store::{self, FrameRec, FrameStore, FrameWriter};
use crate::live_preview::{self, LivePreview};
use crate::zoom_chord::{ChordMark, ZoomChordPoller};
use base64::Engine;
use glam::DVec2;
use serde::{Deserialize, Serialize};
use vuoom_audio::{Anchor, Recorder, Source as AudioSource};
use vuoom_capture::{
    spawn_capture, spawn_region, CaptureHandle, CaptureOptions, CaptureSource, CapturedFrame,
    CropRegion,
};
use vuoom_encode::{
    encode_png_fast_to_vec, estimate_delta_total_bytes, estimate_gif_native_window_and_key,
    estimate_webp_bytes_fast, export_gif_stream_dedup_with_recycle,
    export_webp_stream_dedup_with_recycle, read_png, swizzle_rb, GifSettings, RgbaImage,
    StreamFrame, WebpSettings,
};
use vuoom_input::{normalize, zoom_marks, CaptureRegion, Clock, InputRecorder, RawEvent};
use vuoom_preview::{pack_frame_owned, FrameMeta, PreviewServer};
use vuoom_project::{
    output_duration, source_to_output, ArrowAnnotation, ArrowStyle, AudioKind, AudioTrack,
    Background, CameraOverlay, Caption, CaptionStyle, ClickStyle, Color, CropRect, CursorStyle,
    FrameStyle, HighlightBox, HighlightShape, KeyTap, PointerShape, PointerShapeAt, Project, Rect,
    Shadow, SourceInfo, SpeedRegion, StrokeAnnotation, TextAnnotation, TimeRange, TimelineMap,
    Trim, ZoomConfig, ZoomKeyframe,
};
use vuoom_render::{
    build_scene, build_scene_with_fps, is_plain_1to1, BgFill, Compositor, RenderQuality,
};
use vuoom_zoom::{plan_zooms, simulate, CameraTrack, InputEvent, ZoomMode, ZoomStyle};

/// How a new take starts out (Settings > New recordings), applied when it stops.
#[derive(Debug, Clone, Deserialize)]
pub struct TakeDefaults {
    /// Click ripples.
    pub clicks: bool,
    /// The keystroke overlay (shortcut chips; plain typing never shows).
    pub keys: bool,
    /// Frame preset: `"none"`, `"subtle"` or `"studio"`.
    pub frame: String,
    /// Noise removal on a new microphone track.
    pub denoise: bool,
    /// Auto zooms: a take recorded without pressing the zoom hotkey gets a few calm zooms
    /// planned from its clicks. Pressing the hotkey even once means you're directing the
    /// camera yourself, and only your zooms are used.
    #[serde(default)]
    pub auto_zoom: bool,
    /// The look a smooth pointer starts with (the one last chosen in the editor), so a
    /// custom pointer doesn't have to be set up again for every take.
    #[serde(default)]
    pub pointer: Option<CursorStyle>,
    /// How clicks are shown (the style last chosen in the editor).
    #[serde(default)]
    pub click_style: Option<ClickStyle>,
}

impl Default for TakeDefaults {
    /// What a take got before these were preferences: nothing added.
    fn default() -> Self {
        Self {
            clicks: false,
            keys: false,
            frame: "none".into(),
            denoise: false,
            auto_zoom: false,
            pointer: None,
            click_style: None,
        }
    }
}

impl TakeDefaults {
    /// The look a new take's smooth pointer starts with.
    fn pointer_style(&self) -> CursorStyle {
        self.pointer.clone().unwrap_or_default().clamped()
    }

    /// Set a fresh project up with these defaults.
    fn apply(&self, project: &mut Project) {
        project.show_clicks = self.clicks;
        project.click_style = self.click_style.unwrap_or_default().clamped();
        project.show_keys = self.keys;
        project.frame = frame_for_preset(&self.frame, &project.frame.background);
        for t in &mut project.audio {
            if t.kind == AudioKind::Mic {
                t.denoise = self.denoise;
            }
        }
    }
}

/// Summary returned to the UI when recording stops.
#[derive(Debug, Clone, Serialize)]
pub struct RecordingSummary {
    pub duration: f64,
    pub frames: usize,
    pub zooms: usize,
    /// The zooms were planned from clicks (auto zoom), not placed with the hotkey.
    pub auto_zooms: bool,
    /// Set when the recording was truncated (e.g. the disk filled mid-capture): the clip keeps
    /// every frame written before the failure, and this message explains the shortfall so the
    /// editor can warn the user instead of the whole take failing.
    pub warning: Option<String>,
}

/// The monitor the next recording captures: its Win32 device name (e.g. `\\.\DISPLAY2`),
/// virtual-desktop origin in physical px (for mapping global cursor coordinates) and its
/// physical size (for validating a requested capture region against its bounds).
#[derive(Debug, Clone)]
pub struct MonitorInfo {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

/// A window capture target: the HWND plus its client rect in screen coords, so cursor
/// events (virtual-desktop coords) normalize into client space with the same offset
/// math a monitor capture uses.
#[derive(Debug, Clone, Copy)]
pub struct WindowTarget {
    pub hwnd: isize,
    /// Client-rect origin in screen coords (physical px).
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

/// All annotations on the project, sent to the editor overlay so it can draw selection
/// handles and hit-test for moving/resizing.
#[derive(Debug, Clone, Serialize)]
pub struct AnnotationSet {
    pub texts: Vec<TextAnnotation>,
    pub arrows: Vec<ArrowAnnotation>,
    pub highlights: Vec<HighlightBox>,
    pub strokes: Vec<StrokeAnnotation>,
}

/// One item in a paste payload: a full annotation snapshot from the frontend clipboard,
/// internally tagged by `kind` (`"text"`/`"arrow"`/`"box"`) so all three shapes ride one
/// ordered list, the order is preserved so the first item pasted becomes the primary
/// selection. The clipboard is self-contained (deep copies), so a paste does not depend on
/// the originals still existing.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum PasteItem {
    Text(TextAnnotation),
    Arrow(ArrowAnnotation),
    Box(HighlightBox),
    Stroke(StrokeAnnotation),
}

/// A reference to one freshly-pasted annotation (its kind + new id), returned so the UI can
/// select the pastes (primary = first, the rest as extras).
#[derive(Debug, Clone, Serialize)]
pub struct PastedRef {
    pub kind: String,
    pub id: u32,
}

/// Everything the editor timeline binds to: duration, trim, speed regions, zoom segments.
#[derive(Debug, Clone, Serialize)]
pub struct ClipState {
    /// User-chosen project display title (`None` when unnamed / default).
    pub name: Option<String>,
    pub duration: f64,
    pub trim: Option<Trim>,
    pub speed_regions: Vec<SpeedRegion>,
    pub cuts: Vec<Trim>,
    pub zooms: Vec<ZoomKeyframe>,
    pub show_clicks: bool,
    /// How clicks are shown: the animation, its color, size and speed.
    pub click_style: ClickStyle,
    pub show_keys: bool,
    /// Active framing preset name, derived from the padding (the editor's frame picker).
    pub frame_preset: String,
    /// Active backdrop preset name (`Background::preset_name`), or `""` if the backdrop is a
    /// custom one that matches no preset. Drives the background swatch picker's selection.
    pub background_preset: String,
    /// The exact frame values (padding, corners, shadow, backdrop colors) behind the preset
    /// names above, for the editor's fine-grained frame controls.
    pub frame: FrameInfo,
    /// Recorded audio tracks and how they play (volume, mute).
    pub audio: Vec<AudioTrack>,
    /// The re-drawn pointer, if on.
    pub cursor: Option<CursorStyle>,
    /// Whether the real pointer is in the recorded frames.
    pub pointer_captured: bool,
    /// The webcam bubble, when the take recorded the camera.
    pub camera: Option<CameraOverlay>,
    /// Blur along the camera's movement during zooms and pans.
    pub motion_blur: bool,
    /// Timed captions (source time) and how they look.
    pub captions: Vec<Caption>,
    pub caption_style: CaptionStyle,
    /// The picture's full size in pixels (after the crop, with the frame around it): the
    /// most an export can hold.
    pub out_width: u32,
    pub out_height: u32,
    /// Frames per second the take was recorded at.
    pub source_fps: f64,
}

/// Frame values as the editor sees them (fractions of the output height; colors 0..1 RGB).
#[derive(Debug, Clone, Serialize)]
pub struct FrameInfo {
    pub padding: f64,
    pub corner_radius: f64,
    pub shadow: f64,
    /// `"solid"`, `"gradient"` or `"image"`.
    pub bg_kind: String,
    pub bg_from: [f32; 3],
    pub bg_to: [f32; 3],
    pub bg_angle: f64,
    /// The backdrop picture's file, for an `"image"` backdrop.
    pub bg_image: Option<String>,
}

impl FrameInfo {
    fn of(frame: &FrameStyle) -> Self {
        const DARK: [f32; 3] = [0.08, 0.08, 0.09];
        let rgb = |c: &Color| [c.r, c.g, c.b];
        let (bg_kind, bg_from, bg_to, bg_angle) = match &frame.background {
            Background::Solid(c) => ("solid", rgb(c), rgb(c), 45.0),
            Background::Gradient {
                from,
                to,
                angle_deg,
            } => ("gradient", rgb(from), rgb(to), *angle_deg),
            Background::Image { .. } => ("image", DARK, DARK, 45.0),
            Background::Blur { .. } => ("solid", DARK, DARK, 45.0),
        };
        let bg_image = match &frame.background {
            Background::Image { path } => Some(path.clone()),
            _ => None,
        };
        Self {
            padding: frame.padding,
            corner_radius: frame.corner_radius,
            shadow: frame.shadow.strength,
            bg_kind: bg_kind.into(),
            bg_from,
            bg_to,
            bg_angle,
            bg_image,
        }
    }
}

/// What the drain thread hands back at stop: the disk store, an optional warning describing
/// a mid-recording disk-write truncation (frames written before the failure are kept), and a
/// flag set when the capture channel disconnected before stop was requested (capture ended
/// on its own, e.g. the monitor was unplugged).
type DrainOutcome = Result<(FrameStore, Option<String>, bool), String>;

struct Active {
    /// The clip this take goes on the end of, and the folder holding it, when adding a take.
    base: Option<(Edited, PathBuf)>,
    /// The recorded display's height in pixels (0 = not known).
    screen_height: u32,
    /// Streams frames from the capture channel to the disk store (see `frame_store`).
    drain: Option<JoinHandle<DrainOutcome>>,
    /// Tells the drain thread to stop waiting for further frames.
    drain_stop: Arc<AtomicBool>,
    capture: CaptureHandle,
    recorder: InputRecorder,
    events_rx: Receiver<RawEvent>,
    start_qpc: i64,
    region: Option<CropRegion>,
    /// Virtual-desktop origin (physical px) of the captured monitor.
    mon_origin: (i32, i32),
    /// Poll-based Ctrl+Shift+Z recorder, catches chord presses the keyboard hook misses
    /// (e.g. while an elevated window has focus). Merged with hook marks at stop time.
    zoom_poll: ZoomChordPoller,
    /// The rotated recovery subdir this take streams into. The final manifest is written here
    /// at stop time (not the shared root), so each take is independently recoverable.
    recovery_dir: PathBuf,
    /// Pause spans `(start_qpc, end_qpc)`, an open span means "currently paused".
    /// Converted to cuts at stop time, so pauses stay editable in the timeline.
    pauses: Vec<(i64, Option<i64>)>,
    /// Set at record start when free disk space was low (but above the hard floor): surfaced
    /// as the stop-time warning so the user knows the take started on a nearly-full disk.
    space_warning: Option<String>,
    /// Decoupled live "director's monitor", dropped (and stopped) when recording ends.
    _preview: LivePreview,
    /// Microphone / system-sound captures writing next to the frames.
    audio: crate::audio::Captures,
    /// Audio sources that failed to start (the take goes on without them).
    audio_failed: Vec<String>,
    /// The webcam writing its track next to the frames, and why it couldn't, if it didn't.
    camera: Option<vuoom_camera::CameraRecorder>,
    camera_note: Option<String>,
    /// Whether capture keeps Vuoom's excluded windows (the panel) out of the frames.
    hides_panel: bool,
    /// Whether the real pointer is being captured, and whether the take gets a re-drawn one.
    pointer_captured: bool,
    smooth_cursor: bool,
    /// Nominal rate selected when this recording began, even on a still desktop.
    capture_fps: u32,
}

#[derive(Default)]
struct Edited {
    /// `Arc` so an export can clone a handle under a short lock and then composite/encode
    /// (minutes of work) without holding the `edited` mutex, keeping scrub/edit/record
    /// responsive during export. The store reads frames from disk on demand.
    frames: Option<Arc<FrameStore>>,
    /// `Arc`-wrapped for O(1) zero-copy snapshots in `seek()`, `export_snapshot()`, and undo.
    project: Option<Arc<Project>>,
    track: Option<Arc<CameraTrack>>,
    start_qpc: i64,
    /// Cached measured recording FPS from `frames`, avoiding an O(N) scan over all frame
    /// timestamps on every `clip_state()` snapshot.
    cached_fps: Option<f64>,
    /// Monotonic clip revision bumped whenever a clip is loaded, replaced, restored, or merged.
    clip_rev: u64,
    /// The clip's webcam frames, opened on first use. Dropped with the clip, so no file
    /// handle outlives it (the scratch folder of an opened bundle is deleted after the next open).
    camera: Option<Arc<crate::camera::Frames>>,
    /// Undo history: `(coalesce_tag, project_before_the_edit)`. The tag lets rapid-fire
    /// edits (typing, slider drags) collapse into one undo step.
    undo: Vec<(String, Arc<Project>)>,
    redo: Vec<Arc<Project>>,
}

/// Undo history depth (Arc-shared snapshots keep undo cheap even on mouse-heavy takes).
const UNDO_CAP: usize = 100;

/// Record the current project state before a mutation. Consecutive snapshots carrying the
/// same non-empty `tag` coalesce: only the first keeps its pre-state, so a typing run or a
/// slider drag undoes as a single step. Any snapshot clears the redo branch.
fn snapshot(edited: &mut Edited, tag: &str) {
    let Some(p) = edited.project.as_ref() else {
        return;
    };
    edited.redo.clear();
    if !tag.is_empty() && edited.undo.last().is_some_and(|(t, _)| t == tag) {
        return;
    }
    edited.undo.push((tag.to_string(), Arc::clone(p)));
    if edited.undo.len() > UNDO_CAP {
        edited.undo.remove(0);
    }
}

/// The frame a preset gives: `"none"` (edge-to-edge), `"subtle"` (slim dark mat) or
/// `"studio"` (generous mat + shadow). The preset owns padding, corners and shadow; the
/// backdrop is chosen separately, so `current` is kept, except that a frame switched on over
/// a still-default black backdrop gets a graphite gradient, so the mat doesn't read as a
/// black void.
fn frame_for_preset(preset: &str, current: &Background) -> FrameStyle {
    let black = Background::Solid(Color::BLACK);
    let bg_for_framed = if *current == black {
        Background::preset("graphite").unwrap_or(black)
    } else {
        current.clone()
    };
    match preset {
        "subtle" => FrameStyle {
            background: bg_for_framed,
            padding: 0.04,
            corner_radius: 0.012,
            shadow: Shadow {
                strength: 0.3,
                ..Shadow::default()
            },
        },
        "studio" => FrameStyle {
            background: bg_for_framed,
            padding: 0.075,
            corner_radius: 0.02,
            shadow: Shadow {
                strength: 0.5,
                ..Shadow::default()
            },
        },
        // No frame: edge-to-edge. Keep the backdrop field for round-tripping, but it's
        // never visible (zero padding = the recording fills the whole output).
        _ => FrameStyle {
            background: current.clone(),
            ..FrameStyle::default()
        },
    }
}

/// The range the zoom tool's framed zooms are kept to.
const MIN_AIMED_ZOOM: f64 = 1.2;
const MAX_AIMED_ZOOM: f64 = 4.0;

/// Timestamp unit of a saved bundle's frame index (ticks per second). The QPC epoch and
/// frequency are machine-specific, so bundles store time from the first frame at 10 MHz.
const BUNDLE_TIMEBASE: i64 = 10_000_000;

/// Legacy bundle format (read-only): one entry in `frames/index.json`, giving the frame
/// number, time from start in seconds, and dimensions of one PNG frame.
#[derive(Deserialize)]
struct FrameIndex {
    n: usize,
    t: f64,
    w: u32,
    h: u32,
}

/// The app's recording/editing/export engine, held as Tauri managed state.
pub struct Session {
    preview: PreviewServer,
    compositor: Option<Compositor>,
    /// The picture file the compositor holds as its backdrop, if any.
    backdrop_path: Mutex<Option<String>>,
    /// The picture file the compositor holds as the pointer, if any.
    pointer_path: Mutex<Option<String>>,
    clock: Clock,
    active: Mutex<Option<Active>>,
    edited: Mutex<Edited>,
    /// The capture region chosen by the selector for the next recording (physical px,
    /// monitor-relative); `None` = the full monitor.
    pending_region: Mutex<Option<CropRegion>>,
    /// The monitor the next recording captures; `None` = primary.
    pending_monitor: Mutex<Option<MonitorInfo>>,
    /// The capture source for the next recording: a display (default) or a window. In
    /// window mode `origin`/`size` carry the CLIENT rect in screen coords, which drives
    /// cursor normalization and region validation.
    pending_window: Mutex<Option<WindowTarget>>,
    /// The zoom multiplier chosen for the next recording (1.0 = no zoom).
    pending_zoom: Mutex<f64>,
    /// Frame-rate cap for the next recording (see [`Session::set_capture_fps`]).
    pending_fps: AtomicU32,
    /// The next recording is added to the loaded clip (see [`Session::set_append_take`]).
    append_next: AtomicBool,
    /// Whether the recording panel shows the live picture (see [`Session::set_live_preview`]).
    /// Shared with the running take, so switching it applies at once.
    live_preview_on: Arc<AtomicBool>,
    /// Whether the next recording draws the mouse cursor (see [`Session::set_capture_cursor`]).
    pending_cursor: AtomicBool,
    /// Whether the next take gets a re-drawn, smoothed pointer.
    pending_smooth: AtomicBool,
    /// Audio sources for the next recording (see [`Session::set_capture_audio`]).
    audio_choice: Mutex<AudioChoice>,
    /// A microphone check running outside a recording (level meter only, nothing saved).
    mic_check: Mutex<Option<Recorder>>,
    /// The webcam for the next recording, and the one kept open for the live bubble.
    camera_choice: Mutex<CameraChoice>,
    /// How the next take starts out (see [`TakeDefaults`]).
    take_defaults: Mutex<TakeDefaults>,
    camera: crate::camera::Camera,
    /// The rotated recovery subdir backing the currently-loaded clip (the active recording or
    /// an opened bundle's scratch store). Recovery scanning skips it, so we offer the
    /// *previous* unsaved session rather than the one already in the editor.
    current_recovery: Mutex<Option<PathBuf>>,
    /// Set by `cancel_export` (Cancel button / window-close) to abort an in-flight export.
    /// The GIF/MP4 loops poll it every frame and bail early, deleting the partial file. Reset
    /// to `false` at the start of each export. Only one export runs at a time from the UI, so a
    /// single flag is enough, no per-export token needed.
    export_cancel: AtomicBool,
    /// Monotonic generation token for export size estimation: bumped on every new estimate
    /// request, dialog close / cancel, export start, or clip replacement so obsolete work
    /// aborts immediately instead of competing with active exports or newer slider positions.
    estimate_gen: AtomicU64,
    /// Monotonic clip identity counter bumped on every clip load/replace/merge.
    clip_rev: AtomicU64,
    /// Monotonic invalidation token for the last-published preview frame cache.
    preview_gen: AtomicU64,
    /// Monotonic seek generation token: bumped on every new seek so superseded delta replays
    /// abort mid-GOP without touching the GPU or WebSocket.
    seek_gen: AtomicU64,
    /// Signature of the last composited preview frame pushed to `preview.sink()`, so visually
    /// identical `seek()` calls skip disk decode, GPU compositing, and WebSocket transfer.
    last_preview: Mutex<Option<PreviewKey>>,
    /// Set by `cancel_captions` to stop a model download or a transcription in progress.
    /// Reset when the next one starts (one runs at a time from the UI).
    captions_cancel: Arc<AtomicBool>,
}

/// Where an export is written while it is being encoded: next to `out`, with `.part` before
/// the extension (`demo.gif` -> `demo.part.gif`), so the extension still names the format.
fn export_part_path(out: &Path) -> PathBuf {
    let stem = out
        .file_stem()
        .map_or_else(|| "export".into(), |s| s.to_string_lossy().into_owned());
    let name = match out.extension() {
        Some(ext) => format!("{stem}.part.{}", ext.to_string_lossy()),
        None => format!("{stem}.part"),
    };
    out.with_file_name(name)
}

/// Move a finished export from its `.part` file to the name the user chose, replacing a
/// file already there. If the move fails the partial file is removed, not left behind.
fn finish_export(part: &Path, out: &Path) -> Result<(), String> {
    std::fs::rename(part, out).map_err(|e| {
        let _ = std::fs::remove_file(part);
        format!("could not write {}: {e}", out.display())
    })
}

impl Session {
    /// Start the preview server and GPU compositor.
    ///
    /// # Errors
    /// Returns a message if the preview WebSocket server cannot bind.
    pub fn new() -> Result<Self, String> {
        let preview = tauri::async_runtime::block_on(PreviewServer::start()).map_err(|e| {
            let msg = format!("preview server: {e}");
            tracing::error!("engine boot failed: {msg}");
            msg
        })?;
        // Clear any scratch store left by a previous run's bundle open, its gigabytes would
        // otherwise linger. Recorded sessions are pruned per-take (see `new_session_dir`).
        for scratch in frame_store::scratch_dirs() {
            let _ = std::fs::remove_dir_all(scratch);
        }
        // The GPU compositor backs both preview and export. If it can't be created (no adapter,
        // driver failure) every seek/export downstream returns "no GPU compositor", log it
        // once here at the source instead of leaving those failures unexplained.
        let compositor = Compositor::new();
        if compositor.is_none() {
            tracing::error!("no GPU compositor available, preview and export will not work");
        }
        Ok(Self {
            preview,
            compositor,
            backdrop_path: Mutex::new(None),
            pointer_path: Mutex::new(None),
            clock: Clock::new(),
            active: Mutex::new(None),
            edited: Mutex::new(Edited::default()),
            pending_region: Mutex::new(None),
            pending_monitor: Mutex::new(None),
            pending_window: Mutex::new(None),
            pending_zoom: Mutex::new(ZoomConfig::default().amount),
            pending_fps: AtomicU32::new(DEFAULT_CAPTURE_FPS),
            append_next: AtomicBool::new(false),
            live_preview_on: Arc::new(AtomicBool::new(true)),
            pending_cursor: AtomicBool::new(true),
            pending_smooth: AtomicBool::new(false),
            audio_choice: Mutex::new(AudioChoice::default()),
            mic_check: Mutex::new(None),
            camera_choice: Mutex::new(CameraChoice::default()),
            take_defaults: Mutex::new(TakeDefaults::default()),
            camera: crate::camera::Camera::default(),
            current_recovery: Mutex::new(None),
            export_cancel: AtomicBool::new(false),
            estimate_gen: AtomicU64::new(0),
            clip_rev: AtomicU64::new(0),
            preview_gen: AtomicU64::new(0),
            seek_gen: AtomicU64::new(0),
            last_preview: Mutex::new(None),
            captions_cancel: Arc::new(AtomicBool::new(false)),
        })
    }

    fn next_clip_rev(&self) -> u64 {
        self.clip_rev.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Clear the preview visual-dedup cache so the next `seek()` always composites and sends a
    /// fresh frame (called on clip changes, record-flow transitions, and WS reconnects).
    pub fn invalidate_preview(&self) {
        self.preview_gen.fetch_add(1, Ordering::SeqCst);
        self.seek_gen.fetch_add(1, Ordering::Relaxed);
        *self.last_preview.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Advance the seek generation so any in-flight `seek_with_gen()` aborts before finishing
    /// a stale delta decode or GPU composite.
    pub fn bump_seek_gen(&self) -> u64 {
        self.seek_gen.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Abort any in-flight export size estimation by advancing its generation token.
    pub fn cancel_estimate(&self) {
        self.estimate_gen.fetch_add(1, Ordering::SeqCst);
    }

    fn install_edited(
        &self,
        store: FrameStore,
        project: Project,
        track: CameraTrack,
        start_qpc: i64,
    ) {
        let cached_fps = legacy_rate_estimate(project.source.fps, store.recs(), self.clock);
        let clip_rev = self.next_clip_rev();
        self.cancel_estimate();
        {
            let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
            // Fresh clip → fresh (empty) undo history.
            *edited = Edited {
                frames: Some(Arc::new(store)),
                project: Some(Arc::new(project)),
                track: Some(Arc::new(track)),
                start_qpc,
                cached_fps,
                clip_rev,
                ..Edited::default()
            };
        }
        self.invalidate_preview();
    }

    /// Set the capture region (monitor-relative physical px) for the next recording;
    /// `None` = full display.
    ///
    /// # Errors
    /// Rejects an empty region, or one that falls outside the target monitor's bounds, so a
    /// bad rect fails loudly instead of being silently clamped to a 1px sliver at capture time.
    pub fn set_region(&self, region: Option<CropRegion>) -> Result<(), String> {
        if let Some(r) = region {
            // Smallest region worth recording (matches the selector's own minimum). Below this
            // the crop would be a useless sliver.
            const MIN_PX: u32 = 8;
            if r.w < MIN_PX || r.h < MIN_PX {
                return Err("capture region is empty".into());
            }
            // When the target monitor's size is known, the region must land on it. We reject by
            // how much actually falls INSIDE the monitor, not by a strict edge test: an origin
            // outside (or barely inside) the monitor is what `clamp_region` collapses to a 1px
            // sliver, whereas a rect that merely overhangs the far edge by a pixel (rounding at
            // the selector) still clamps to a sensible crop and is fine. The monitor may be
            // unset (e.g. a full-primary target that never went through the selector), then we
            // can only reject a degenerate rect, not an out-of-bounds one.
            if let Some(m) = self
                .pending_monitor
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
            {
                if m.w > 0 && m.h > 0 {
                    let visible_w = m.w.saturating_sub(r.x).min(r.w);
                    let visible_h = m.h.saturating_sub(r.y).min(r.h);
                    if visible_w < MIN_PX || visible_h < MIN_PX {
                        return Err(format!(
                            "capture region {}×{} at ({}, {}) is outside the {}×{} monitor",
                            r.w, r.h, r.x, r.y, m.w, m.h
                        ));
                    }
                }
            }
        }
        *self
            .pending_region
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = region;
        Ok(())
    }

    /// Set the monitor the next recording (and its selector screenshot) captures.
    /// Display mode: clears any window target.
    pub fn set_monitor(&self, monitor: Option<MonitorInfo>) -> Result<(), String> {
        *self
            .pending_monitor
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = monitor;
        *self
            .pending_window
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        Ok(())
    }

    /// Capture a top-level window instead of a display. `x/y/w/h` describe the client
    /// rect in screen coords (physical px); `monitor` is the window's display, used for
    /// selector placement and the region border.
    pub fn set_capture_window(
        &self,
        hwnd: isize,
        x: i32,
        y: i32,
        w: u32,
        h: u32,
        monitor: MonitorInfo,
    ) -> Result<(), String> {
        if w < 8 || h < 8 {
            return Err("capture window is too small".into());
        }
        *self
            .pending_window
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(WindowTarget { hwnd, x, y, w, h });
        *self
            .pending_monitor
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(monitor);
        *self
            .pending_region
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        Ok(())
    }

    fn pending_window(&self) -> Option<WindowTarget> {
        *self
            .pending_window
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Set the zoom multiplier for the next recording (clamped to a sane range).
    pub fn set_zoom_amount(&self, amount: f64) -> Result<(), String> {
        *self.pending_zoom.lock().unwrap_or_else(|e| e.into_inner()) = amount.clamp(1.0, 4.0);
        Ok(())
    }

    /// Show or hide the live picture in the recording panel. Off, the recording's drain
    /// stops copying frames for it and nothing is drawn, which frees processor time on a
    /// slower computer. Takes effect at once, also during a take.
    pub fn set_live_preview(&self, on: bool) -> Result<(), String> {
        self.live_preview_on.store(on, Ordering::Relaxed);
        Ok(())
    }

    /// Cap the next recording's capture rate. 30 keeps disks and GIFs lean, 60 is smooth
    /// for MP4, and without a cap a 144 Hz display would deliver (and store) 144 frames a
    /// second of mostly identical content.
    pub fn set_capture_fps(&self, fps: u32) -> Result<(), String> {
        self.pending_fps
            .store(fps.clamp(10, 120), Ordering::Relaxed);
        Ok(())
    }

    /// Show or hide the mouse cursor in the next recording. Zooms still follow the cursor
    /// either way (they are driven by the input log, not the pixels). With `smooth`, the
    /// take also gets a re-drawn, smoothed pointer (meant for a hidden real one).
    pub fn set_capture_cursor(&self, show: bool, smooth: bool) -> Result<(), String> {
        self.pending_cursor.store(show, Ordering::Relaxed);
        self.pending_smooth.store(smooth, Ordering::Relaxed);
        Ok(())
    }

    /// Turn the re-drawn pointer on (`Some`, its look) or off (`None`).
    pub fn set_cursor_style(&self, style: Option<CursorStyle>) -> Result<(), String> {
        let style = style.map(CursorStyle::clamped);
        // A new pointer picture is read first, so a file that isn't one is refused.
        let new_picture = style
            .as_ref()
            .and_then(CursorStyle::image_path)
            .filter(|path| !self.holds_pointer(path));
        if let Some(path) = new_picture {
            load_pointer(path)?;
            self.invalidate_preview();
        }
        self.with_project("cursor-style", |p| {
            p.cursor = style;
            Ok(())
        })
    }

    /// Whether the compositor already holds the pointer picture at `path`.
    fn holds_pointer(&self, path: &str) -> bool {
        let held = self.pointer_path.lock().unwrap_or_else(|e| e.into_inner());
        held.as_deref() == Some(path)
    }

    /// Keep the compositor's pointer picture in step with the project's pointer: load the
    /// picture when it changes, drop it when the pointer isn't one. A picture that can no
    /// longer be read (moved, deleted) leaves Vuoom's own pointer, and the log says why.
    fn sync_pointer(&self, compositor: &Compositor, cursor: Option<&CursorStyle>) {
        let want = cursor.and_then(CursorStyle::image_path);
        let mut held = self.pointer_path.lock().unwrap_or_else(|e| e.into_inner());
        if held.as_deref() == want {
            return;
        }
        match want.map(load_pointer) {
            Some(Ok((w, h, px))) => compositor.set_pointer_image(Some((&px, w, h))),
            Some(Err(e)) => {
                tracing::warn!("pointer picture: {e}");
                compositor.set_pointer_image(None);
            }
            None => compositor.set_pointer_image(None),
        }
        *held = want.map(str::to_owned);
    }

    /// Choose the audio the next recording captures: the microphone (`mic_device` = an
    /// endpoint id, `None` for the system default) and/or everything the speakers play.
    pub fn set_capture_audio(
        &self,
        mic: bool,
        mic_device: Option<String>,
        system: bool,
    ) -> Result<(), String> {
        let choice = AudioChoice {
            mic,
            mic_device,
            system,
        };
        *self.audio_choice.lock().unwrap_or_else(|e| e.into_inner()) = choice;
        Ok(())
    }

    /// Start (or stop) a microphone check: a live level for the recording UI's meter,
    /// nothing is saved. Ignored while recording (the take's own capture feeds the meter).
    pub fn set_mic_check(&self, on: bool, device: Option<String>) -> Result<(), String> {
        // Read the recording flag on its own: `start_recording` takes `active` and then
        // `mic_check`, so holding `mic_check` while locking `active` could deadlock.
        let recording = self
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        // Open the device before taking the lock: it can take a moment, and the level
        // meter polls through the same lock.
        let next = if on && !recording {
            let anchor = Anchor {
                start_qpc: self.clock.now(),
                freq: self.clock.freq(),
            };
            Some(Recorder::start(AudioSource::Mic(device), None, anchor)?)
        } else {
            None
        };
        *self.mic_check.lock().unwrap_or_else(|e| e.into_inner()) = next;
        Ok(())
    }

    /// Peak levels (0..1) since the last call, `(mic, system)`: from the running take, or
    /// from the mic check when not recording.
    pub fn audio_levels(&self) -> (f32, f32) {
        {
            let active = self.active.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(a) = active.as_ref() {
                return (
                    crate::audio::level(&a.audio, AudioKind::Mic),
                    crate::audio::level(&a.audio, AudioKind::System),
                );
            }
        }
        let check = self.mic_check.lock().unwrap_or_else(|e| e.into_inner());
        (check.as_ref().map_or(0.0, Recorder::level), 0.0)
    }

    /// The loaded clip's track of `kind` as it plays (with any voice clean-up), as WAV
    /// bytes in source time, for the editor's waveform and preview playback. Cleaning a
    /// long take can take seconds the first time; the result is cached.
    pub fn audio_track_wav(&self, kind: AudioKind) -> Result<Vec<u8>, String> {
        let dir = self
            .current_recovery
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or("no recording")?;
        let track = self
            .edited
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .project
            .as_ref()
            .and_then(|p| p.audio.iter().find(|t| t.kind == kind).cloned())
            .unwrap_or_else(|| AudioTrack::new(kind));
        let pcm = crate::audio::track_pcm(&dir, &track)?;
        Ok(vuoom_audio::wav::encode(&pcm))
    }

    /// Set a track's volume (linear, 0..4) and mute. Drags coalesce into one undo step.
    pub fn set_audio_track(&self, kind: AudioKind, gain: f32, muted: bool) -> Result<(), String> {
        self.with_project("audio-track", |p| {
            let track = p
                .audio
                .iter_mut()
                .find(|t| t.kind == kind)
                .ok_or("no such audio track")?;
            track.gain = gain.clamp(0.0, AudioTrack::MAX_GAIN);
            track.muted = muted;
            Ok(())
        })
    }

    /// Turn a track's voice clean-up on or off. Unlike volume drags, every toggle is its
    /// own undo step.
    pub fn set_audio_cleanup(
        &self,
        kind: AudioKind,
        denoise: bool,
        level: bool,
    ) -> Result<(), String> {
        self.with_project("", |p| {
            let track = p
                .audio
                .iter_mut()
                .find(|t| t.kind == kind)
                .ok_or("no such audio track")?;
            track.denoise = denoise;
            track.level = level;
            Ok(())
        })
    }

    /// Grab a single full-display frame and return it as a `data:image/png;base64,…` URL,
    /// the still backdrop the region selector draws on (no transparent window needed).
    pub fn screenshot(&self) -> Result<String, String> {
        // Window mode: grab the window's client area via PrintWindow instead of a
        // display frame, so the selector backdrop shows exactly what will record.
        if let Some(w) = self.pending_window() {
            return screenshot_window(w.hwnd);
        }
        let monitor = self
            .pending_monitor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|m| m.name.clone());
        let (rx, handle) = spawn_region(None, monitor);
        let frame = rx.recv_timeout(std::time::Duration::from_secs(3));
        // Stop the capture thread on every path, including a timeout, so a slow or failed
        // grab can't leak a live capture session and its GPU/duplication resources.
        handle.stop();
        let frame = frame.map_err(|e| format!("screenshot capture failed: {e}"))?;
        let img = RgbaImage::new(frame.width, frame.height, swizzle_rb(&frame.bgra));
        // The picker is waiting on this, and it is on screen only while framing the shot.
        let png = encode_png_fast_to_vec(&img).map_err(|e| e.to_string())?;
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
        Ok(format!("data:image/png;base64,{b64}"))
    }

    /// `count` evenly spaced thumbnails of the recorded frames (not composited), each
    /// `width` px wide, as PNG data URLs, for the timeline filmstrip. Each is the keyframe
    /// nearest its spot: a filmstrip can't show the difference, and replaying the deltas up
    /// to the exact frame, 120 times over, kept a long 4K take busy for many seconds.
    pub fn thumbnails(&self, count: u32, width: u32) -> Result<Vec<String>, String> {
        use rayon::prelude::*;
        let (store, start_qpc, duration) = {
            let edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
            let project = edited.project.as_ref().ok_or("no recording")?;
            (
                Arc::clone(edited.frames.as_ref().ok_or("no recording")?),
                edited.start_qpc,
                project.source.duration,
            )
        };
        let count = count.clamp(1, 120);
        let width = width.clamp(16, 480);
        // Resolve & deduplicate anchor indices BEFORE decoding pixels so we never retain 32
        // full-resolution 4K BGRA frames (~1 GiB) in memory at once.
        let mut unique_anchors = Vec::new();
        let mut anchor_to_unique = std::collections::HashMap::<usize, usize>::new();
        let mut slot_map = Vec::with_capacity(count as usize);
        for k in 0..count {
            let t = (f64::from(k) + 0.5) / f64::from(count) * duration;
            let idx = nearest_idx(store.recs(), self.clock, start_qpc, t).ok_or("no frames")?;
            let anchor = store.anchor_index_near(idx).ok_or("no keyframe")?;
            let u = if let Some(&existing) = anchor_to_unique.get(&anchor) {
                existing
            } else {
                let next = unique_anchors.len();
                anchor_to_unique.insert(anchor, next);
                unique_anchors.push(anchor);
                next
            };
            slot_map.push(u);
        }
        // Decode one full frame at a time -> shrink immediately (~50 KB) -> drop full 4K frame.
        let mut shrunk = Vec::with_capacity(unique_anchors.len());
        for anchor in unique_anchors {
            let frame = store.keyframe_near(anchor)?;
            let (fw, fh) = (frame.width, frame.height);
            let small = crate::live_preview::shrink(&frame.bgra, fw, (0, 0, fw, fh), width.min(fw));
            shrunk.push(small);
        }
        let encoded: Vec<String> = shrunk
            .par_iter()
            .map(|small| -> Result<String, String> {
                let png = encode_png_fast_to_vec(small).map_err(|e| e.to_string())?;
                let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
                Ok(format!("data:image/png;base64,{b64}"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(slot_map.into_iter().map(|u| encoded[u].clone()).collect())
    }

    /// The localhost port the webview connects to for the live preview.
    #[must_use]
    pub fn preview_port(&self) -> u16 {
        // A caller querying the port is about to connect a fresh WebSocket client; drop any
        // cached preview signature so the next `seek()` always delivers a frame to it.
        self.invalidate_preview();
        self.preview.port()
    }

    /// The per-session auth token the webview must present in the preview WS URL. Without it
    /// the server refuses the upgrade, so another local process cannot read the preview.
    #[must_use]
    pub fn preview_token(&self) -> String {
        self.preview.token().to_string()
    }

    /// Whether the GPU compositor initialized. When `false`, seek/preview/export cannot
    /// work, but recording still does: capture, the live monitor, input hooks and the
    /// disk-backed frame store never touch the compositor. The frontend queries this once
    /// at boot to warn up front instead of failing every operation with a cryptic string.
    #[must_use]
    pub fn has_gpu(&self) -> bool {
        self.compositor.is_some()
    }

    /// The GPU preview and export run on, for diagnostics.
    pub fn gpu_summary(&self) -> String {
        match &self.compositor {
            Some(c) => c.adapter().to_string(),
            None => "none found (preview and export can't run)".into(),
        }
    }

    /// Whether the next recording keeps Vuoom's capture-excluded windows (the recording panel)
    /// out of its frames wherever they sit, so the panel may stay on screen over the recorded
    /// area. True for window captures (other windows are never part of a window's frames) and
    /// for displays Desktop Duplication can record; the probe opens a duplication briefly.
    pub fn capture_hides_panel(&self) -> bool {
        if self.pending_window().is_some() {
            return true;
        }
        let monitor = self
            .pending_monitor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|m| m.name.clone());
        vuoom_capture::duplication_available(monitor.as_deref())
    }

    /// Whether the running recording keeps capture-excluded windows out of its frames (see
    /// [`Session::capture_hides_panel`]); `false` when nothing is recording.
    pub fn recording_hides_panel(&self) -> bool {
        let active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        active.as_ref().is_some_and(|a| a.hides_panel)
    }

    /// Begin capturing the primary display + global input.
    pub fn start_recording(&self) -> Result<(), String> {
        // macOS: without Screen Recording access the stream would deliver nothing at all.
        #[cfg(target_os = "macos")]
        if !vuoom_capture::screen_access() {
            return Err(vuoom_capture::PERMISSION_ERROR.into());
        }
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if active.is_some() {
            return Err("already recording".into());
        }
        let region = *self
            .pending_region
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let window = self.pending_window();
        let monitor = self
            .pending_monitor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let source = match &window {
            Some(w) => CaptureSource::Window { hwnd: w.hwnd },
            None => CaptureSource::Monitor {
                name: monitor.as_ref().map(|m| m.name.clone()),
            },
        };
        // Cursor normalization offset: the monitor origin for display capture, the client
        // origin for window capture (window frames arrive client-sized).
        let mon_origin = window.map_or_else(
            || monitor.as_ref().map_or((0, 0), |m| (m.x, m.y)),
            |w| (w.x, w.y),
        );
        let amount = *self.pending_zoom.lock().unwrap_or_else(|e| e.into_inner());

        // Guard the recording volume BEFORE creating anything: raw uncompressed BGRA streams to
        // disk at ~250 MB/s (1080p) to ~1 GB/s (4K), so without a check a take can silently fill
        // a system disk in minutes. Estimate the write size from the capture dimensions (region,
        // else monitor, else a 1080p fallback) and block if free space is under the hard floor;
        // warn (surfaced at stop) if it's above the floor but only a few minutes' worth.
        let (est_w, est_h) = region
            .map(|r| (r.w, r.h))
            .or_else(|| window.as_ref().map(|w| (w.w, w.h)))
            .or_else(|| monitor.as_ref().map(|m| (m.w, m.h)))
            .unwrap_or((1920, 1080));
        let _ = std::fs::create_dir_all(frame_store::recovery_root());
        let space_warning = match frame_store::free_space_bytes(&frame_store::recovery_root()) {
            // A probe failure means "unknown", don't block the user on it.
            None => None,
            Some(free) => check_free_space(free, est_w, est_h).map_err(|e| {
                tracing::error!("refusing to start recording: {e}");
                e
            })?,
        };

        // An added take keeps the loaded clip to join it to. Everything else replaces it.
        let base_dir = self
            .current_recovery
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .filter(|_| self.append_next.swap(false, Ordering::Relaxed));
        // Rotate: this take streams into its own fresh recovery subdir, so the previous
        // session's store survives until a later recording ages it out. `new_session_dir`
        // prunes older sessions first, keeping disk use bounded.
        let recovery_dir = frame_store::new_session_dir();
        // Take the previous clip out before creating the new store. If the store can't be
        // created the take never starts, so the clip goes back, still loaded, and an added
        // take stays armed for the next try.
        let previous = std::mem::take(&mut *self.edited.lock().unwrap_or_else(|e| e.into_inner()));
        let writer = match FrameWriter::create(recovery_dir.clone()) {
            Ok(writer) => writer,
            Err(e) => {
                tracing::error!("could not open frame store for recording: {e}");
                *self.edited.lock().unwrap_or_else(|e| e.into_inner()) = previous;
                if base_dir.is_some() {
                    self.append_next.store(true, Ordering::Relaxed);
                }
                return Err(e);
            }
        };
        let base = base_dir.map(|dir| (previous, dir));
        *self
            .current_recovery
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(recovery_dir.clone());

        // Persist a minimal manifest up front so a hard crash mid-recording leaves a
        // *detectable* session, recovery keys off `project.json` existing. The real
        // dimensions and duration are rebuilt from the incrementally-written frame index at
        // recover time (see `recover_session`); this placeholder just has to parse. Without
        // it, a crash before stop would strand the on-disk frames with nothing to open them.
        let (rw, rh) = region.map_or((0, 0), |r| (r.w, r.h));
        let capture_fps = self.pending_fps.load(Ordering::Relaxed);
        let mut placeholder = Project::new(SourceInfo {
            path: String::new(),
            width: rw,
            height: rh,
            fps: f64::from(capture_fps),
            duration: 0.0,
        });
        // A recovered take must still know its pointer was hidden and re-drawn, and start out
        // like a take that stopped normally.
        self.take_defaults
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .apply(&mut placeholder);
        placeholder.pointer_captured = self.pending_cursor.load(Ordering::Relaxed);
        placeholder.cursor = self
            .pending_smooth
            .load(Ordering::Relaxed)
            .then(|| self.new_pointer_style());
        if let Ok(json) = placeholder.to_json() {
            let _ = std::fs::write(frame_store::project_path(&recovery_dir), json);
        }

        // Latch the recording epoch BEFORE spawning capture/input, so no frame or event that
        // arrives during startup can be stamped earlier than the epoch (a negative time would
        // otherwise slip into normalization / zoom planning).
        let start_qpc = self.clock.now();
        let pointer_captured = self.pending_cursor.load(Ordering::Relaxed);
        let smooth_cursor = self.pending_smooth.load(Ordering::Relaxed);
        let opts = CaptureOptions {
            max_fps: capture_fps,
            cursor: pointer_captured,
        };
        let crop = match &window {
            Some(w) => Some(crate::windows_list::client_crop(w.hwnd, w.w, w.h, region)),
            None => region,
        };
        let (frames_rx, capture) = spawn_capture(crop, &source, opts);
        let hides_panel = window.is_some() || capture.backend().hides_excluded_windows();
        let (recorder, events_rx) = InputRecorder::start();
        // The live preview is handed small copies of the recorded frames by the drain below
        // (it never waits on the preview). One capture, not two: Desktop Duplication allows
        // a single capture of a display per process.
        let (tap_tx, tap_rx) = sync_channel(1);
        let sink = self.preview.sink();
        let preview_on = Arc::clone(&self.live_preview_on);
        let tap_on = Arc::clone(&preview_on);
        let preview = LivePreview::start(
            tap_rx,
            region,
            mon_origin,
            amount,
            !pointer_captured,
            sink,
            preview_on,
        );
        let tap_busy = preview.busy_flag();
        self.cancel_estimate();
        self.invalidate_preview();
        // Stream frames straight to disk so recording length is bounded by disk, not RAM.
        let drain_stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&drain_stop);
        let probe_dir = recovery_dir.clone();
        let recycler = capture.clone();
        let drain = std::thread::spawn(move || -> DrainOutcome {
            let mut writer = writer;
            let mut last_tap: Option<std::time::Instant> = None;
            // If a disk write fails mid-recording, stop writing but keep draining the
            // channel (so capture never blocks and RAM stays bounded) and remember why,
            // at stop we finalize with the frames already on disk instead of erroring the
            // whole take out.
            let mut write_err: Option<String> = None;
            // Set if the capture channel disconnects before a stop was requested, i.e. the
            // capture ended on its own (monitor unplugged, WGC session died). We keep the
            // frames already on disk and surface a warning instead of ending silently.
            let mut ended_early = false;
            // Proactive low-disk guard: re-probe free space every `DISK_CHECK_EVERY` frames
            // (cheap, a few times a second at most, never per frame) and stop writing before
            // the volume actually fills. Reuses the salvage + warning path, so we keep the
            // frames already on disk instead of hard-filling the user's disk.
            let mut since_disk_check: u32 = 0;
            loop {
                match frames_rx.recv_timeout(Duration::from_millis(200)) {
                    Ok(f) => {
                        let tap_due =
                            last_tap.is_none_or(|t| t.elapsed() >= live_preview::TAP_EVERY);
                        if tap_due
                            && tap_on.load(Ordering::Relaxed)
                            && !tap_busy.load(Ordering::Acquire)
                        {
                            last_tap = Some(std::time::Instant::now());
                            tap_busy.store(true, Ordering::Release);
                            if tap_tx.try_send(live_preview::sample(&f)).is_err() {
                                tap_busy.store(false, Ordering::Release);
                            }
                        }
                        if write_err.is_none() {
                            since_disk_check += 1;
                            if since_disk_check >= DISK_CHECK_EVERY {
                                since_disk_check = 0;
                                if let Some(free) = frame_store::free_space_bytes(&probe_dir) {
                                    if free < DRAIN_STOP_FLOOR_BYTES {
                                        write_err = Some(format!(
                                            "low on space, ~{} MB left",
                                            free / (1024 * 1024)
                                        ));
                                    }
                                }
                            }
                        }
                        if write_err.is_none() {
                            if let Err(e) = writer.push(f) {
                                write_err = Some(e);
                            }
                            // The buffer of the frame the store is done with goes back to
                            // the capture, to be filled again instead of allocating one.
                            if let Some(buffer) = writer.take_spare() {
                                recycler.recycle(buffer);
                            }
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        if stop_flag.load(Ordering::Relaxed) {
                            break;
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        ended_early = !stop_flag.load(Ordering::Relaxed);
                        break;
                    }
                }
            }
            // A write that failed after the last frame went into the disk queue.
            if write_err.is_none() {
                write_err = writer.settle().err();
            }
            let store = if write_err.is_some() {
                writer.finish_salvage()?
            } else {
                writer.finish()?
            };
            Ok((store, write_err, ended_early))
        });

        // Audio opens after the drain is running: opening a device takes a good part of a
        // second, and with nothing taking frames meanwhile the capture's queue overflowed and
        // every take lost its opening frames. Each track lays its
        // packets onto the timeline by their counter timestamps. The mic check is stopped
        // first so it doesn't hold a second stream on the same device.
        *self.mic_check.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let choice = self
            .audio_choice
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let anchor = Anchor {
            start_qpc,
            freq: self.clock.freq(),
        };
        let (audio, audio_failed) = crate::audio::start(&choice, &recovery_dir, anchor);
        // The webcam is usually already open (its bubble showed while framing), so it starts
        // writing from its next frame; a camera that isn't open yet is opened here.
        let cam_choice = self
            .camera_choice
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let cam_clock = vuoom_camera::Clock {
            start_qpc,
            freq: self.clock.freq(),
        };
        let (camera, camera_note) = self.camera.start(&cam_choice, &recovery_dir, cam_clock);

        *active = Some(Active {
            base,
            drain: Some(drain),
            drain_stop,
            capture,
            region,
            mon_origin,
            recorder,
            events_rx,
            start_qpc,
            zoom_poll: ZoomChordPoller::start(),
            recovery_dir,
            pauses: Vec::new(),
            space_warning,
            _preview: preview,
            audio,
            audio_failed,
            camera,
            camera_note,
            hides_panel,
            pointer_captured,
            smooth_cursor,
            capture_fps,
            screen_height: monitor.as_ref().map_or(0, |m| m.h),
        });
        Ok(())
    }

    /// Pause / resume the running recording. Capture keeps running; the paused span is
    /// turned into a cut at stop time, so it never appears in the output (and can be
    /// restored in the editor if the pause was a mistake).
    pub fn set_record_paused(&self, paused: bool) -> Result<(), String> {
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        let session = active.as_mut().ok_or("not recording")?;
        let now = self.clock.now();
        let open = session.pauses.last().is_some_and(|(_, e)| e.is_none());
        if paused && !open {
            session.pauses.push((now, None));
        } else if !paused && open {
            if let Some((_, e)) = session.pauses.last_mut() {
                *e = Some(now);
            }
        }
        Ok(())
    }

    /// Stop capturing and build the editable project (plan zooms, simulate the camera).
    pub fn stop_recording(&self) -> Result<RecordingSummary, String> {
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        let Some(mut session) = active.take() else {
            return Err("not recording".into());
        };
        // Latch stop QPC BEFORE tearing down capture so narrating over a still screen
        // (where DXGI/SCK suppress unchanged frames) keeps the full take duration instead
        // of truncating at the last visual change.
        let stop_qpc = self.clock.now();
        // Mark the intended stop BEFORE tearing down capture: stopping the capture drops the
        // channel sender, which the drain sees as a disconnect. With the flag already set, that
        // self-inflicted disconnect isn't misread as the capture ending on its own.
        session.drain_stop.store(true, Ordering::Relaxed);
        session._preview.stop(); // tear down the live monitor before post-processing
        session.capture.stop();
        session.recorder.stop();
        let mut audio_failed = std::mem::take(&mut session.audio_failed);
        let (audio_tracks, late) = crate::audio::finish(std::mem::take(&mut session.audio));
        audio_failed.extend(late);
        let (camera_overlay, camera_late) =
            crate::camera::finish(session.camera.take(), &session.recovery_dir);
        let camera_note = session.camera_note.take().or(camera_late);

        // Let the drain thread flush remaining frames and hand back the disk store. A disk
        // write that failed mid-recording comes back as a warning (not an error): the frames
        // written before the failure are kept and the take truncates gracefully. The trailing
        // flag is set when capture disconnected before we asked it to (monitor unplugged etc.).
        let drained = session
            .drain
            .take()
            .ok_or_else(|| "recording already stopped".to_string())
            .and_then(|drain| {
                drain.join().map_err(|_| {
                    tracing::error!("frame drain thread panicked");
                    "frame drain thread panicked".to_string()
                })?
            });
        let (store, write_warning, capture_ended_early) = match drained {
            Ok(drained) => drained,
            Err(e) => {
                // Adding a take must never cost the clip it was being added to.
                if let Some((base, dir)) = session.base.take() {
                    self.restore_base(base, dir);
                }
                return Err(e);
            }
        };
        // Capture has wound down by now (its sender is dropped and the drain has joined), so the
        // shared drop counter is settled. A non-zero count means the bounded channel overflowed,
        // frames the drain couldn't keep up with, which we may surface as a warning below.
        let dropped = session.capture.dropped();
        let raw_events: Vec<RawEvent> = session.events_rx.try_iter().collect();

        // No frames means the screen capture never started (or was stopped instantly), fail
        // loudly so the editor shows a clear message instead of a silent, empty player.
        if store.is_empty() {
            tracing::error!("recording stopped with no frames, screen capture never produced any");
            // Adding a take must never cost the clip it was being added to.
            if let Some((base, dir)) = session.base.take() {
                self.restore_base(base, dir);
            }
            return Err("No frames were captured, screen capture failed to start.".into());
        }

        let (width, height) = store.recs().first().map_or((1920, 1080), |r| (r.w, r.h));
        let last_frame_dur = store.recs().last().map_or(0.0, |r| {
            self.clock.seconds_between(session.start_qpc, r.qpc)
        });
        // On a healthy stop, hold the final image through the latched stop timestamp so
        // narration, webcam, and cursor motion over a static slide are preserved in full.
        // If disk space ran out or capture died early, end cleanly at the last stored frame.
        let duration = if write_warning.is_none() && !capture_ended_early {
            self.clock
                .seconds_between(session.start_qpc, stop_qpc)
                .max(last_frame_dur)
        } else {
            last_frame_dur
        };

        // Map the cursor into the captured area. Cursor events are in virtual-desktop
        // physical coords; the crop is monitor-relative, so offset by the monitor origin.
        let region = compose_capture_region(session.mon_origin, session.region, width, height);
        let freq = self.clock.freq();
        let mut events: Vec<InputEvent> = raw_events
            .iter()
            .filter_map(|e| normalize(e, &region, session.start_qpc, freq))
            .collect();
        // Manual zoom: each Ctrl+Shift+Z press becomes a deliberate zoom at the cursor.
        let zoom_key = vuoom_input::zoom_chord();
        let marks = zoom_marks(&raw_events, &region, session.start_qpc, freq, zoom_key);
        events.extend(marks);

        // Merge in poll-detected chord presses the hook missed (e.g. elevated-window
        // focus), without this, the live preview can show a zoom that the final edit
        // silently drops. Hook marks within 0.3s win to avoid duplicates.
        let hook_mark_times: Vec<f64> = events
            .iter()
            .filter(|e| e.is_zoom_mark())
            .map(InputEvent::t)
            .collect();
        let poll_marks = session.zoom_poll.finish();
        events.extend(merge_poll_chord_marks(
            &poll_marks,
            &hook_mark_times,
            &region,
            self.clock,
            session.start_qpc,
            duration,
        ));
        events.sort_by(|a, b| a.t().total_cmp(&b.t()));

        let amount = *self.pending_zoom.lock().unwrap_or_else(|e| e.into_inner());
        let auto_zoom = self
            .take_defaults
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .auto_zoom;
        let hotkey_used = events.iter().any(InputEvent::is_zoom_mark);
        let auto_zooms = auto_zoom && amount > 1.0 && !hotkey_used;
        let cfg = ZoomConfig {
            amount,
            auto_zoom_on_click: auto_zooms,
            ..ZoomConfig::default()
        };
        let zooms = plan_zooms(&events, duration, &cfg);
        // Unchanged pixels produce no frames. Keep the requested timeline cadence
        // for smooth pointer and zoom animation, even if the desktop barely changed.
        let fps = f64::from(session.capture_fps);
        let track = simulate(&events, &zooms, duration, fps.max(1.0), &cfg);

        let mut project = Project::new(SourceInfo {
            path: String::new(),
            width,
            height,
            fps,
            duration,
        });
        let zoom_count = zooms.len();
        let frame_count = store.len();
        project.zoom_config = cfg; // so a reopened project re-simulates at the same zoom level
        project.zooms = zooms;
        project.events = events; // persisted so a reopened project can re-simulate panning

        // Shortcut/special key taps for the optional keystroke overlay. Plain typing is
        // deliberately never labeled (privacy + noise), see vuoom_input::keys.
        project.key_taps = extract_key_taps(&raw_events, self.clock, session.start_qpc, duration);

        // Paused spans become ordinary cuts: skipped by playback/export, but visible and
        // restorable in the editor if a pause was hit by mistake.
        project.cuts = pauses_to_cuts(&session.pauses, self.clock, session.start_qpc, duration);
        project.audio = audio_tracks;
        project.camera = camera_overlay;
        self.take_defaults
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .apply(&mut project);
        project.pointer_captured = session.pointer_captured;
        project.cursor = session.smooth_cursor.then(|| self.new_pointer_style());
        project.screen_height = session.screen_height;
        // The real pointer's shape through the take (arrow, text beam, hand...), for the
        // re-drawn pointer to follow.
        project.pointer_shapes =
            extract_pointer_shapes(&raw_events, self.clock, session.start_qpc, duration);

        // Persist the manifest next to the on-disk frames (in this take's own recovery
        // subdir): together they make the recording recoverable if the app crashes or is
        // closed before exporting.
        if let Ok(json) = project.to_json() {
            let _ = std::fs::write(frame_store::project_path(&session.recovery_dir), json);
        }

        // An added take goes on the end of the clip it was recorded for.
        if let Some((base, dir)) = session.base.take() {
            let (take_dir, take_qpc) = (&session.recovery_dir, session.start_qpc);
            let (summary, note) = self.join_take(base, dir, store, &project, take_dir, take_qpc);
            let warning = note.or(write_warning);
            return Ok(RecordingSummary { warning, ..summary });
        }

        self.install_edited(store, project, track, session.start_qpc);

        // Any drop is worth a log line (helps diagnose choppy takes after the fact); only a
        // material shortfall becomes a user-facing warning below.
        if dropped > 0 {
            tracing::warn!(
                "capture dropped {dropped} frame(s) during recording; kept {frame_count}"
            );
        }

        // Surface the first thing that went wrong, if anything: a mid-recording disk stop
        // (an actual write failure, or the drain's proactive low-space cutoff) is the most
        // specific cause; then a capture that ended on its own; then a take that came out
        // choppy because capture outran the drain; finally, if the take completed cleanly, the
        // heads-up that it *started* on a low-space disk.
        let warning = if let Some(e) = write_warning {
            tracing::warn!("recording truncated mid-capture to protect the disk ({e}); kept {frame_count} frames");
            Some(format!(
                "Recording was cut short to protect your disk, {e}. Kept the {frame_count} frames captured before that."
            ))
        } else if capture_ended_early {
            tracing::warn!("capture ended before stop was requested (monitor disconnected?); kept {frame_count} frames");
            Some(
                "Capture ended unexpectedly (monitor disconnected?). Kept the frames recorded up to that point."
                    .to_string(),
            )
        } else if let Some(w) = dropped_frames_warning(dropped, frame_count) {
            Some(w)
        } else if let Some(w) = crate::audio::warning(&audio_failed) {
            Some(w)
        } else if let Some(w) = camera_note {
            Some(w)
        } else {
            session.space_warning.take()
        };

        Ok(RecordingSummary {
            duration,
            frames: frame_count,
            zooms: zoom_count,
            auto_zooms,
            warning,
        })
    }

    /// Put a clip back as the loaded one, after a take that was to join it didn't.
    fn restore_base(&self, mut base: Edited, dir: PathBuf) {
        base.clip_rev = self.next_clip_rev();
        *self.edited.lock().unwrap_or_else(|e| e.into_inner()) = base;
        *self
            .current_recovery
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(dir);
        self.invalidate_preview();
    }

    /// Join a finished take onto `base`, the clip it was recorded for, and make that the
    /// loaded clip. Whatever goes wrong, the clip survives and the take stays in its own
    /// folder, where Recover can still find it: the note says so.
    fn join_take(
        &self,
        base: Edited,
        dir: PathBuf,
        store: FrameStore,
        take: &Project,
        take_dir: &Path,
        take_qpc: i64,
    ) -> (RecordingSummary, Option<String>) {
        let summary = |project: &Project, frames: usize| RecordingSummary {
            duration: project.source.duration,
            frames,
            zooms: project.zooms.len(),
            auto_zooms: false,
            warning: None,
        };
        let same_size = |p: &Project| {
            (p.source.width, p.source.height) == (take.source.width, take.source.height)
        };
        let (Some(project), base_qpc) = (base.project.clone(), base.start_qpc) else {
            self.restore_base(base, dir);
            let empty = summary(take, store.len());
            return (empty, Some("There was no clip to add this take to.".into()));
        };
        let frames_before = base.frames.as_ref().map_or(0, |f| f.len());
        if !same_size(&project) {
            let result = summary(&project, frames_before);
            self.restore_base(base, dir);
            let note = format!(
                "The new take is {} x {} and this clip is {} x {}, so it wasn't added. \
                 File > Recover last session opens it on its own.",
                take.source.width, take.source.height, project.source.width, project.source.height
            );
            return (result, Some(note));
        }
        let at = project.source.duration;
        let shift = base_qpc + (at * self.clock.freq() as f64).round() as i64 - take_qpc;
        drop(store);
        let joined = match frame_store::append_store(&dir, take_dir, shift) {
            Ok(joined) => joined,
            Err(e) => {
                tracing::error!("adding a take failed: {e}");
                let result = summary(&project, frames_before);
                self.restore_base(base, dir);
                let note = format!(
                    "The take couldn't be added ({e}). File > Recover last session opens it \
                     on its own."
                );
                return (result, Some(note));
            }
        };
        let mut project = (*project).clone();
        project.audio = crate::audio::append(
            std::mem::take(&mut project.audio),
            &dir,
            &take.audio,
            take_dir,
            at,
        );
        project.append(take);
        if let Ok(json) = project.to_json() {
            let _ = std::fs::write(frame_store::project_path(&dir), json);
        }
        let _ = std::fs::remove_dir_all(take_dir);
        let note = take.camera.is_some().then(|| {
            "The added take's camera isn't shown: a clip has one camera track.".to_string()
        });
        let result = summary(&project, joined.len());
        let cached_fps = legacy_rate_estimate(project.source.fps, joined.recs(), self.clock);
        let clip_rev = self.next_clip_rev();
        let mut merged = Edited {
            frames: Some(Arc::new(joined)),
            project: Some(Arc::new(project)),
            start_qpc: base_qpc,
            cached_fps,
            clip_rev,
            ..Edited::default()
        };
        resimulate(&mut merged);
        self.cancel_estimate();
        *self.edited.lock().unwrap_or_else(|e| e.into_inner()) = merged;
        *self
            .current_recovery
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(dir);
        self.invalidate_preview();
        (result, note)
    }

    /// Load the built-in sample clip (see `sample.rs`) as if it had just been recorded.
    pub fn load_sample(&self) -> Result<RecordingSummary, String> {
        use crate::sample::{self, FPS, HEIGHT, SECONDS, WIDTH};
        // Off the take rotation: trying the sample must never push out a real take. The
        // old clip goes first, it may be an earlier sample in this same folder.
        self.cancel_estimate();
        self.invalidate_preview();
        *self.edited.lock().unwrap_or_else(|e| e.into_inner()) = Edited::default();
        let dir = frame_store::sample_dir();
        let mut writer = FrameWriter::create(dir.clone())?;
        let start_qpc = self.clock.now();
        let tick = self.clock.freq() as f64 / f64::from(FPS);
        for i in 0..SECONDS * FPS {
            writer.push(CapturedFrame {
                width: WIDTH,
                height: HEIGHT,
                bgra: sample::frame(f64::from(i) / f64::from(FPS)),
                qpc: start_qpc + (f64::from(i) * tick) as i64,
                dirty: None,
            })?;
        }
        let store = writer.finish()?;
        let duration = f64::from(SECONDS);
        let mut project = Project::new(SourceInfo {
            path: String::new(),
            width: WIDTH,
            height: HEIGHT,
            fps: f64::from(FPS),
            duration,
        });
        let events = sample::events();
        let cfg = ZoomConfig {
            auto_zoom_on_click: true,
            ..ZoomConfig::default()
        };
        let zooms = plan_zooms(&events, duration, &cfg);
        let track = simulate(&events, &zooms, duration, f64::from(FPS), &cfg);
        project.zooms = zooms;
        project.zoom_config = cfg;
        project.events = events;
        // A new take's look, so the sample shows what a recording of yours will get.
        self.take_defaults
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .apply(&mut project);
        project.show_clicks = true;
        project.pointer_captured = false;
        project.cursor = Some(self.new_pointer_style());
        let summary = RecordingSummary {
            duration,
            frames: store.len(),
            zooms: project.zooms.len(),
            auto_zooms: true,
            warning: None,
        };
        if let Ok(json) = project.to_json() {
            let _ = std::fs::write(frame_store::project_path(&dir), json);
        }
        *self
            .current_recovery
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(dir);
        self.install_edited(store, project, track, start_qpc);
        Ok(summary)
    }

    /// Whether the next recording goes on the end of the loaded clip, instead of replacing it.
    pub fn set_append_take(&self, on: bool) {
        self.append_next.store(on, Ordering::Relaxed);
    }

    /// Composite the frame at time `t` (seconds) and publish it to the preview, using a
    /// generation token reserved before `spawn_blocking` so queued seeks are cancelled
    /// immediately if a newer scrub arrives first.
    ///
    /// `max_width` is how wide the editor's stage shows it, in screen pixels. The frame is
    /// composited at that size, not the take's: the stage would only scale a full-size
    /// frame down again, after it had been rendered, read back, sent and drawn at up to
    /// ten times the pixels. `None` renders at full size.
    pub fn seek_with_gen(
        &self,
        t: f64,
        max_width: Option<u32>,
        my_seek: u64,
    ) -> Result<(), String> {
        let is_stale = || self.seek_gen.load(Ordering::Relaxed) != my_seek;
        if is_stale() {
            return Ok(());
        }
        // Snapshot the consistent (project, track, frames, epoch, clip_rev) tuple under a
        // short lock, then release it before the disk read + GPU composite + readback
        // (~50-150ms at 4K) so a scrub never serializes with edits. Cloning the handles
        // together preserves a coherent snapshot the same way the export paths do.
        let (project, track, store, start_qpc, clip_rev) = {
            let edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
            (
                Arc::clone(edited.project.as_ref().ok_or("no recording")?),
                Arc::clone(edited.track.as_ref().ok_or("no recording")?),
                Arc::clone(edited.frames.as_ref().ok_or("no frames")?),
                edited.start_qpc,
                edited.clip_rev,
            )
        };
        let compositor = self.compositor.as_ref().ok_or("no GPU compositor")?;
        let preview_gen = self.preview_gen.load(Ordering::SeqCst);
        let idx = nearest_idx(store.recs(), self.clock, start_qpc, t).ok_or("no frames")?;
        let pixels_id = store.pixels_id_at(idx).ok_or("no frames")?;

        let (out_w, out_h) = project.output_dims();
        let max_width = max_width.map(|w| w.max(PREVIEW_MIN_WIDTH));
        let (out_w, out_h) = scaled_dims(out_w, out_h, max_width, false);
        let scene = build_preview_scene(&project, &track, out_w, out_h, t);
        let cam_frames = scene.camera.and_then(|_| self.camera_frames());
        let cam_idx = cam_frames
            .as_deref()
            .and_then(|cf| scene.camera.and_then(|b| cf.index_at(b.t)));
        let bg = background_fill(&project.frame);
        let backdrop_path = match &project.frame.background {
            Background::Image { path } => Some(path.as_str()),
            _ => None,
        };
        let pointer_path = project.cursor.as_ref().and_then(CursorStyle::image_path);

        // Skip disk LZ4 decode, GPU compositing, readback, and WebSocket transfer when the
        // resolved preview picture is visually identical to the last published frame (e.g.
        // static screen stretches during playback, or edits to SVG-owned annotations).
        if self
            .last_preview
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|prev| {
                prev.matches(
                    clip_rev,
                    out_w,
                    out_h,
                    pixels_id,
                    cam_idx,
                    bg,
                    backdrop_path,
                    pointer_path,
                    &scene,
                )
            })
        {
            return Ok(());
        }

        let Some(frame) = store.frame_cancellable(idx, &is_stale)? else {
            return Ok(());
        };
        if is_stale() {
            return Ok(());
        }
        self.sync_backdrop(compositor, &project.frame);
        self.sync_pointer(compositor, project.cursor.as_ref());
        let cam = cam_idx.and_then(|_| crate::camera::frame_for(&scene, cam_frames.as_deref()));
        let rgba = compositor.composite_scene_with_quality(
            &frame.bgra,
            Some(frame.pixels_id),
            frame.width,
            frame.height,
            out_w,
            out_h,
            &scene,
            bg,
            cam.as_deref().map(Decoded::image),
            RenderQuality::Preview,
        );
        if is_stale() {
            compositor.recycle(rgba);
            return Ok(());
        }
        let meta = FrameMeta {
            stride: out_w * 4,
            height: out_h,
            width: out_w,
            frame_number: 0,
            target_time_ns: (t * 1e9) as u64,
        };
        self.preview.sink().publish(pack_frame_owned(rgba, meta));
        if self.preview_gen.load(Ordering::SeqCst) == preview_gen {
            *self.last_preview.lock().unwrap_or_else(|e| e.into_inner()) = Some(PreviewKey {
                clip_rev,
                out_w,
                out_h,
                pixels_id,
                cam_idx,
                bg,
                backdrop_path: backdrop_path.map(str::to_owned),
                pointer_path: pointer_path.map(str::to_owned),
                scene,
            });
        }
        Ok(())
    }

    /// Request that any in-flight GIF/MP4 export (or export size estimate) abort at the next
    /// frame boundary. Idempotent and safe to call when no export is running, the flag is
    /// reset at the start of each export. The aborting loop deletes its partial output file
    /// (see `export_gif_impl` / `export_mp4_impl`).
    pub fn cancel_export(&self) {
        self.export_cancel.store(true, Ordering::SeqCst);
        self.cancel_estimate();
    }

    /// Note that the loaded take reached a file the user chose (a saved project, a GIF, an
    /// MP4), so a later recording can prune it without asking.
    fn mark_take_kept(&self) {
        let dir = self
            .current_recovery
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(dir) = dir {
            frame_store::mark_kept(&dir);
        }
    }

    /// Composite the output-timeline frames (honoring trim + speed regions) and export an
    /// optimized GIF to `out_path`. `progress(done, total)` is called as frames composite
    /// and once more when encoding finishes.
    ///
    /// Uses the pure-Rust encoder so export works with no external tools installed.
    pub fn export_gif(
        &self,
        out_path: String,
        fps: u32,
        width: Option<u32>,
        quality: u8,
        dither: bool,
        progress: &(dyn Fn(u32, u32) + Sync),
    ) -> Result<(), String> {
        let out = Path::new(&out_path);
        let part = export_part_path(out);
        self.export_gif_impl(
            part.to_string_lossy().into_owned(),
            fps,
            width,
            quality,
            dither,
            progress,
        )
        .and_then(|()| finish_export(&part, out))
        .inspect(|_| self.mark_take_kept())
        .map_err(|e| {
            tracing::error!("GIF export failed: {e}");
            e
        })
    }

    fn export_gif_impl(
        &self,
        out_path: String,
        fps: u32,
        width: Option<u32>,
        quality: u8,
        dither: bool,
        progress: &dyn Fn(u32, u32),
    ) -> Result<(), String> {
        let settings = GifSettings {
            fps,
            width: None,
            quality,
            dither,
            ..GifSettings::readme()
        };
        self.export_image_sequence_pipelined(
            &out_path,
            fps,
            width,
            |count, sample_frame, next_frame, out, recycle| {
                export_gif_stream_dedup_with_recycle(
                    count,
                    sample_frame,
                    next_frame,
                    &settings,
                    out,
                    &|done, total| {
                        progress(done as u32, total as u32);
                    },
                    recycle,
                )
                .map_err(|e| e.to_string())
            },
        )
    }

    /// Composite the output-timeline frames (honoring trim + speed regions) and export an
    /// animated WebP to `out_path`. `progress(done, total)` ticks per frame and once on write.
    pub fn export_webp(
        &self,
        out_path: String,
        fps: u32,
        width: Option<u32>,
        quality: u8,
        lossless: bool,
        progress: &(dyn Fn(u32, u32) + Sync),
    ) -> Result<(), String> {
        let out = Path::new(&out_path);
        let part = export_part_path(out);
        self.export_webp_impl(
            part.to_string_lossy().into_owned(),
            fps,
            width,
            quality,
            lossless,
            progress,
        )
        .and_then(|()| finish_export(&part, out))
        .inspect(|_| self.mark_take_kept())
        .map_err(|e| {
            tracing::error!("WebP export failed: {e}");
            e
        })
    }

    fn export_webp_impl(
        &self,
        out_path: String,
        fps: u32,
        width: Option<u32>,
        quality: u8,
        lossless: bool,
        progress: &dyn Fn(u32, u32),
    ) -> Result<(), String> {
        let settings = WebpSettings {
            fps,
            width: None,
            quality,
            lossless,
            method: if lossless { 2 } else { 3 },
        };
        self.export_image_sequence_pipelined(
            &out_path,
            fps,
            width,
            |count, _, next_frame, out, recycle| {
                export_webp_stream_dedup_with_recycle(
                    count,
                    next_frame,
                    &settings,
                    out,
                    &|done, total| {
                        progress(done as u32, total as u32);
                    },
                    recycle,
                )
                .map_err(|e| e.to_string())
            },
        )
    }

    /// Snapshots the immutable project/store handles needed for an export without holding
    /// `self.edited` locked during the encode.
    fn export_snapshot(
        &self,
        width: Option<u32>,
        even: bool,
    ) -> Result<ExportSnapshot<'_>, String> {
        // Abort any in-flight size estimation so it never competes with the real export.
        self.cancel_estimate();
        self.export_cancel.store(false, Ordering::SeqCst);
        let (project, track, store, start_qpc) = {
            let edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
            (
                Arc::clone(edited.project.as_ref().ok_or("no recording")?),
                Arc::clone(edited.track.as_ref().ok_or("no recording")?),
                Arc::clone(edited.frames.as_ref().ok_or("no frames")?),
                edited.start_qpc,
            )
        };
        if store.is_empty() {
            return Err("no frames".into());
        }
        let compositor = self.compositor.as_ref().ok_or("no GPU compositor")?;
        self.sync_backdrop(compositor, &project.frame);
        self.sync_pointer(compositor, project.cursor.as_ref());

        let (out_w, out_h) = project.output_dims();
        let (out_w, out_h) = scaled_dims(out_w, out_h, width, even);
        let bg = background_fill(&project.frame);
        Ok((
            project,
            track,
            store,
            start_qpc,
            compositor,
            (out_w, out_h),
            bg,
        ))
    }

    /// 3-stage pipelined compositor + encoder runner for GIF and animated WebP exports,
    /// combining lock-free identical-frame skipping (`FrameKey`), precomputed `TimelineMap`,
    /// double-buffered GPU readback (`ExportStream`), and RGBA frame buffer recycling.
    fn export_image_sequence_pipelined<E>(
        &self,
        out_path: &str,
        fps: u32,
        width: Option<u32>,
        encode: E,
    ) -> Result<(), String>
    where
        E: FnOnce(
            usize,
            &mut dyn FnMut(usize) -> Result<RgbaImage, String>,
            &mut dyn FnMut(usize) -> Result<StreamFrame, String>,
            &Path,
            &dyn Fn(Vec<u8>),
        ) -> Result<(), String>,
    {
        let (project, track, store, start_qpc, compositor, (out_w, out_h), bg) =
            self.export_snapshot(width, false)?;
        let (t0, span, regions, cuts) = out_mapping(&project);
        let timeline = TimelineMap::new(span, &regions, &cuts);
        let d_out = timeline.output_duration();
        let count = ((d_out * f64::from(fps)).ceil() as usize).max(1);
        let cam_frames = self.camera_frames();
        let clock = self.clock;
        let cancel = &self.export_cancel;

        let result = std::thread::scope(|scope| -> Result<(), String> {
            let mut prev_sample_key: Option<(FrameKey, RgbaImage)> = None;
            let frame_0_key = std::cell::RefCell::new(None::<FrameKey>);
            let timeline_ref = &timeline;
            let mut sample_frame = |i: usize| -> Result<RgbaImage, String> {
                if cancel.load(Ordering::SeqCst) {
                    return Err("export cancelled".into());
                }
                let t_out = (i as f64 / f64::from(fps)).min(d_out);
                let t_src = t0 + timeline_ref.output_to_source(t_out);
                let idx = nearest_idx_paced(store.recs(), clock, start_qpc, t_src, fps)
                    .ok_or("no frames")?;
                let pixels_id = store.pixels_id_at(idx).ok_or("no frames")?;
                let scene =
                    build_scene_with_fps(&project, &track, out_w, out_h, t_src, f64::from(fps));
                let cam_idx = cam_frames
                    .as_ref()
                    .and_then(|cf| scene.camera.and_then(|b| cf.index_at(b.t)));
                if i == 0 {
                    *frame_0_key.borrow_mut() = Some(FrameKey {
                        pixels_id,
                        cam_idx,
                        scene: scene.clone(),
                    });
                }
                if let Some((pk, prev_img)) = &prev_sample_key {
                    if pk.matches(pixels_id, cam_idx, &scene) {
                        return Ok(prev_img.clone());
                    }
                }
                let frame = store.frame(idx)?;
                let cam =
                    cam_idx.and_then(|_| crate::camera::frame_for(&scene, cam_frames.as_deref()));
                let rgba = compositor.composite_scene(
                    &frame.bgra,
                    Some(frame.pixels_id),
                    frame.width,
                    frame.height,
                    out_w,
                    out_h,
                    &scene,
                    bg,
                    cam.as_deref().map(Decoded::image),
                );
                let img = RgbaImage::new(out_w, out_h, rgba);
                prev_sample_key = Some((
                    FrameKey {
                        pixels_id,
                        cam_idx,
                        scene,
                    },
                    img.clone(),
                ));
                Ok(img)
            };

            let mut out_rx: Option<Receiver<Result<StreamFrame, String>>> = None;
            let mut next_frame = |start_i: usize| -> Result<StreamFrame, String> {
                if cancel.load(Ordering::SeqCst) {
                    return Err("export cancelled".into());
                }
                if out_rx.is_none() {
                    let initial_key = frame_0_key.borrow_mut().take();
                    let high_res = u64::from(out_w) * u64::from(out_h) > 2_500_000;
                    let (read_cap, enc_cap) = if high_res {
                        (2, 1)
                    } else {
                        (READ_AHEAD, ENCODE_AHEAD)
                    };
                    let (read_tx, read_rx) = sync_channel::<Result<ReadMsg, String>>(read_cap);
                    let (tx, rx) = sync_channel::<Result<StreamFrame, String>>(enc_cap);
                    let (store_ref, project_ref, track_ref) = (&store, &project, &track);
                    let cam_ref = &cam_frames;
                    scope.spawn(move || {
                        read_export_frames(
                            start_i,
                            count,
                            initial_key,
                            store_ref,
                            project_ref,
                            track_ref,
                            cam_ref.as_deref(),
                            clock,
                            start_qpc,
                            t0,
                            timeline_ref,
                            d_out,
                            out_w,
                            out_h,
                            fps,
                            cancel,
                            &read_tx,
                        );
                    });
                    scope.spawn(move || {
                        let mut stream = compositor.begin_export_stream();
                        let mut emit = |rgba: Vec<u8>| -> Result<(), ()> {
                            tx.send(Ok(StreamFrame::Image(RgbaImage::new(out_w, out_h, rgba))))
                                .map_err(|_| ())
                        };
                        for msg in read_rx {
                            if cancel.load(Ordering::SeqCst) {
                                let _ = tx.send(Err("export cancelled".into()));
                                break;
                            }
                            match msg {
                                Ok(ReadMsg::Repeat) => {
                                    if stream.flush(&mut emit).is_err()
                                        || tx.send(Ok(StreamFrame::Repeat)).is_err()
                                    {
                                        break;
                                    }
                                }
                                Ok(ReadMsg::Frame(rf)) => {
                                    let ReadFrame { frame, scene, cam } = *rf;
                                    if stream
                                        .push(
                                            &frame.bgra,
                                            Some(frame.pixels_id),
                                            frame.width,
                                            frame.height,
                                            out_w,
                                            out_h,
                                            &scene,
                                            bg,
                                            cam.as_deref().map(Decoded::image),
                                            &mut emit,
                                        )
                                        .is_err()
                                    {
                                        break;
                                    }
                                }
                                Err(e) => {
                                    let _ = stream.flush(&mut emit);
                                    let _ = tx.send(Err(e));
                                    break;
                                }
                            }
                        }
                        let _ = stream.finish(&mut emit);
                    });
                    out_rx = Some(rx);
                }
                match out_rx.as_ref().unwrap().recv() {
                    Ok(Ok(frame)) => Ok(frame),
                    Ok(Err(e)) => Err(e),
                    Err(_) => Err("export cancelled".into()),
                }
            };

            let recycle = |buf: Vec<u8>| compositor.recycle(buf);
            let res = encode(
                count,
                &mut sample_frame,
                &mut next_frame,
                Path::new(out_path),
                &recycle,
            );
            // Drop the receiver immediately if encoding stopped early so upstream threads exit.
            drop(out_rx);
            res
        });

        if result.is_err() {
            let _ = std::fs::remove_file(out_path);
        }
        if self.export_cancel.load(Ordering::SeqCst) {
            return Err("export cancelled".into());
        }
        result
    }

    /// Composite the output timeline and encode an H.264 MP4 to `out_path`, streaming one
    /// frame at a time with universal identical-frame dedup and double-buffered GPU readback.
    pub fn export_mp4(
        &self,
        out_path: String,
        fps: u32,
        width: Option<u32>,
        quality: u8,
        audio: bool,
        progress: &(dyn Fn(u32, u32) + Sync),
    ) -> Result<(), String> {
        let out = Path::new(&out_path);
        let part = export_part_path(out);
        self.export_mp4_impl(
            part.to_string_lossy().into_owned(),
            fps,
            width,
            quality,
            audio,
            progress,
        )
        .and_then(|()| finish_export(&part, out))
        .inspect(|_| self.mark_take_kept())
        .map_err(|e| {
            tracing::error!("MP4 export failed: {e}");
            e
        })
    }

    fn export_mp4_impl(
        &self,
        out_path: String,
        fps: u32,
        width: Option<u32>,
        quality: u8,
        audio: bool,
        progress: &(dyn Fn(u32, u32) + Sync),
    ) -> Result<(), String> {
        enum Mp4Msg {
            /// Direct GPU-mapped RGBA -> NV12 frame (`w * h * 3 / 2` bytes, 62.5% smaller than RGBA).
            Nv12(Vec<u8>),
            /// Plain 1:1 frame passed directly from `FrameStore` BGRA -> NV12 (zero 33 MB RGBA copy).
            Bgra(Arc<Vec<u8>>),
            Repeat,
        }

        let (project, track, store, start_qpc, compositor, (raw_w, raw_h), bg) =
            self.export_snapshot(width, true)?;
        let (out_w, out_h) = crate::mp4::fit_h264(raw_w, raw_h);
        let (t0, span, regions, cuts) = out_mapping(&project);
        let timeline = TimelineMap::new(span, &regions, &cuts);
        let d_out = timeline.output_duration();
        let total = ((d_out * f64::from(fps)).ceil() as usize).max(1);

        let dir = self
            .current_recovery
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let cam_frames = self.camera_frames();
        let mix = match (audio, dir) {
            (true, Some(d)) => crate::audio::Mix::load(&d, &project, t0, span, &regions, &cuts),
            _ => None,
        };

        let stopped = AtomicBool::new(false);
        let cancel = &self.export_cancel;
        let clock = self.clock;
        let high_res = u64::from(out_w) * u64::from(out_h) > 2_500_000;
        // Direct NV12 buffers are 62.5% smaller than RGBA (12.4 MB vs 33.2 MB at 4K), so we can
        // keep 2 frames in flight at 4K with less total RAM than 1 RGBA frame while eliminating
        // GPU-CPU pipeline bubbles.
        let (read_cap, enc_cap) = if high_res {
            (2, 2)
        } else {
            (READ_AHEAD, ENCODE_AHEAD)
        };
        let nv12_len = (out_w as usize) * (out_h as usize) * 3 / 2;
        let result = std::thread::scope(|scope| -> Result<(), String> {
            let (frames_tx, frames_rx) = sync_channel::<Result<ReadMsg, String>>(read_cap);
            let (rgba_tx, rgba_rx) = sync_channel::<Mp4Msg>(enc_cap);
            let (nv12_rec_tx, nv12_rec_rx) = sync_channel::<Vec<u8>>(enc_cap + 2);
            let (store_ref, project_ref, track_ref) = (&store, &project, &track);
            let (timeline_ref, cam_ref) = (&timeline, &cam_frames);
            scope.spawn(move || {
                read_export_frames(
                    0,
                    total,
                    None,
                    store_ref,
                    project_ref,
                    track_ref,
                    cam_ref.as_deref(),
                    clock,
                    start_qpc,
                    t0,
                    timeline_ref,
                    d_out,
                    out_w,
                    out_h,
                    fps,
                    cancel,
                    &frames_tx,
                );
            });
            let (path, stopped_ref) = (out_path.as_str(), &stopped);
            let encoding = scope.spawn(move || -> Result<(), String> {
                let mut encoder = crate::mp4::Mp4Encoder::new(
                    Path::new(path),
                    out_w,
                    out_h,
                    fps,
                    quality,
                    mix.is_some(),
                )?;
                let mut mix = mix.filter(|_| encoder.has_audio());
                let audio_rate = f64::from(vuoom_audio::OUTPUT_RATE);
                let mut audio_done = 0u64;
                for (i, msg) in rgba_rx.iter().enumerate() {
                    if cancel.load(Ordering::SeqCst) {
                        encoder.cancel();
                        return Err("export cancelled".into());
                    }
                    let write_res = match &msg {
                        Mp4Msg::Nv12(nv12) => encoder.write_nv12(nv12, i as u32),
                        Mp4Msg::Bgra(bgra) => encoder.write_bgra(bgra, i as u32),
                        Mp4Msg::Repeat => encoder.write_repeat(i as u32),
                    };
                    // Runtime frame-0 HW -> SW automatic fallback: older Intel QSV, AMD AMF, or
                    // busy NVENC sessions can succeed setup lazily and fail on WriteSample(0).
                    if let Err(hw_err) = write_res {
                        if i == 0 && encoder.is_hardware() {
                            tracing::warn!(
                                "Hardware MP4 encoder failed on frame 0 ({hw_err}); \
                                 falling back to software H.264 encoder"
                            );
                            encoder.cancel();
                            let _ = std::fs::remove_file(path);
                            encoder = crate::mp4::Mp4Encoder::new_software(
                                Path::new(path),
                                out_w,
                                out_h,
                                fps,
                                quality,
                                mix.is_some(),
                            )?;
                            mix = mix.filter(|_| encoder.has_audio());
                            match &msg {
                                Mp4Msg::Nv12(nv12) => encoder.write_nv12(nv12, 0)?,
                                Mp4Msg::Bgra(bgra) => encoder.write_bgra(bgra, 0)?,
                                Mp4Msg::Repeat => encoder.write_repeat(0)?,
                            }
                        } else {
                            encoder.cancel();
                            return Err(hw_err);
                        }
                    }
                    if let Mp4Msg::Nv12(nv12) = msg {
                        let _ = nv12_rec_tx.try_send(nv12);
                    }
                    if let Some(mix) = &mix {
                        let lead = crate::mp4::AUDIO_LEAD_SECS;
                        let end = (i + 1) as f64 / f64::from(fps) + lead;
                        let until = (end * audio_rate).round() as u64;
                        let until = until.min(mix.frames());
                        if until > audio_done {
                            let chunk = mix.render(audio_done, (until - audio_done) as usize);
                            encoder.write_audio(&chunk, audio_done)?;
                            audio_done = until;
                            if audio_done == mix.frames() {
                                encoder.end_audio();
                            }
                        }
                    }
                    progress(i as u32 + 1, total as u32 + 1);
                }
                if cancel.load(Ordering::SeqCst) || stopped_ref.load(Ordering::SeqCst) {
                    encoder.cancel();
                    return Ok(());
                }
                encoder.finish()
            });

            let mut frame_err: Option<String> = None;
            let mut stream = compositor.begin_export_stream();
            let mut emit_mapped =
                |rgba_rows: &[u8], padded_bpr: u32, w: u32, h: u32| -> Result<(), ()> {
                    let mut nv12 = nv12_rec_rx
                        .try_recv()
                        .ok()
                        .filter(|b| b.len() == nv12_len)
                        .unwrap_or_else(|| vec![0u8; nv12_len]);
                    let (w, h) = (w as usize, h as usize);
                    let (y_plane, uv_plane) = nv12.split_at_mut(w * h);
                    crate::mp4::pixels_to_nv12_strided::<false>(
                        rgba_rows,
                        padded_bpr as usize,
                        w,
                        h,
                        y_plane,
                        w,
                        uv_plane,
                        w,
                    );
                    rgba_tx.send(Mp4Msg::Nv12(nv12)).map_err(|_| ())
                };
            for item in frames_rx {
                if cancel.load(Ordering::SeqCst) {
                    frame_err = Some("export cancelled".into());
                    break;
                }
                match item {
                    Ok(ReadMsg::Repeat) => {
                        if stream.flush_mapped(&mut emit_mapped).is_err()
                            || rgba_tx.send(Mp4Msg::Repeat).is_err()
                        {
                            break;
                        }
                    }
                    Ok(ReadMsg::Frame(rf)) => {
                        let ReadFrame { frame, scene, cam } = *rf;
                        let cam_img = cam.as_deref().map(Decoded::image);
                        // Zero-copy 1:1 plain fast path: hand BGRA directly to NV12 encoder.
                        if is_plain_1to1(frame.width, frame.height, out_w, out_h, &scene, cam_img) {
                            if stream.flush_mapped(&mut emit_mapped).is_err()
                                || rgba_tx.send(Mp4Msg::Bgra(Arc::clone(&frame.bgra))).is_err()
                            {
                                break;
                            }
                            continue;
                        }
                        if stream
                            .push_mapped(
                                &frame.bgra,
                                Some(frame.pixels_id),
                                frame.width,
                                frame.height,
                                out_w,
                                out_h,
                                &scene,
                                bg,
                                cam_img,
                                &mut emit_mapped,
                            )
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(e) => {
                        frame_err = Some(e);
                        break;
                    }
                }
            }
            if frame_err.is_none() {
                let _ = stream.finish_mapped(&mut emit_mapped);
            } else {
                drop(stream);
            }
            stopped.store(frame_err.is_some(), Ordering::SeqCst);
            drop(rgba_tx);
            let encoded = encoding
                .join()
                .unwrap_or_else(|_| Err("the MP4 encoder stopped unexpectedly".into()));
            frame_err.map_or(encoded, Err)
        });
        if result.is_err() {
            let _ = std::fs::remove_file(&out_path);
        }
        result?;
        progress(total as u32 + 1, total as u32 + 1);
        Ok(())
    }

    /// Estimate the export size (bytes) by encoding contiguous sample windows of the
    /// output frames at the chosen settings and extrapolating (see `docs/06-Export.md`,
    /// GIF has no closed-form size formula).
    ///
    /// Windows must be contiguous: the encoder delta-compresses consecutive frames, so a
    /// strided sample would see artificially large frame-to-frame changes and wildly
    /// overestimate. A 1-frame encode per window isolates keyframe cost from delta cost.
    pub fn estimate_gif(
        &self,
        fps: u32,
        width: Option<u32>,
        quality: u8,
        dither: bool,
    ) -> Result<u64, String> {
        let settings = GifSettings {
            fps,
            width: None,
            quality,
            dither,
            ..GifSettings::readme()
        };
        self.estimate_delta_export(fps, width, |frames| {
            estimate_gif_native_window_and_key(frames, &settings).map_err(|e| e.to_string())
        })
    }

    /// Estimate the animated WebP export size (bytes) using contiguous sample windows.
    pub fn estimate_webp(
        &self,
        fps: u32,
        width: Option<u32>,
        quality: u8,
        lossless: bool,
    ) -> Result<u64, String> {
        // Method 2 + fast estimate (skips SharpYUV) keeps live slider feedback snappy while
        // closely tracking final animated WebP output size.
        let settings = WebpSettings {
            fps,
            width: None,
            quality,
            lossless,
            method: 2,
        };
        self.estimate_delta_export(fps, width, |frames| {
            let window_bytes =
                estimate_webp_bytes_fast(frames, &settings).map_err(|e| e.to_string())?;
            let key_bytes =
                estimate_webp_bytes_fast(&frames[0..1], &settings).map_err(|e| e.to_string())?;
            Ok((window_bytes, key_bytes))
        })
    }

    fn estimate_delta_export<M>(
        &self,
        fps: u32,
        width: Option<u32>,
        mut measure: M,
    ) -> Result<u64, String>
    where
        M: FnMut(&[RgbaImage]) -> Result<(u64, u64), String>,
    {
        /// Sample windows can still miss the clip's busiest stretch; nudge up.
        const MOTION_FUDGE: f64 = 1.15;
        const WINDOW: usize = 12;

        // Every new estimate bumps the generation token so any earlier in-flight estimate
        // immediately aborts instead of competing for disk/GPU/CPU.
        let my_gen = self.estimate_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let is_cancelled = || self.estimate_gen.load(Ordering::SeqCst) != my_gen;

        // Detach the state the sampling needs under a short lock, then drop the real lock so the
        // GPU compositing + throwaway sample encodes below run unlocked (they only read, never
        // mutate `edited`). `undo`/`redo` stay empty, the helpers read only project/track/
        // frames/start_qpc. The Arc-shared frame store reads from disk on demand.
        let edited = {
            let guard = self.edited.lock().unwrap_or_else(|e| e.into_inner());
            Edited {
                frames: guard.frames.as_ref().map(Arc::clone),
                project: guard.project.clone(),
                track: guard.track.clone(),
                start_qpc: guard.start_qpc,
                cached_fps: guard.cached_fps,
                clip_rev: guard.clip_rev,
                ..Edited::default()
            }
        };
        let total = self.output_frame_count(&edited, fps)?;
        let win = WINDOW.min(total);
        // One mid-clip window for short clips, two spread out for longer ones.
        let starts: Vec<usize> = if total >= 4 * win {
            vec![total / 5, total * 3 / 5]
        } else {
            vec![(total - win) / 2]
        };

        let mut windows: Vec<(u64, u64, usize)> = Vec::with_capacity(starts.len());
        for &start in &starts {
            if is_cancelled() {
                return Err("estimate cancelled".into());
            }
            let start = start.min(total - win);
            let indices: Vec<usize> = (start..start + win).collect();
            let frames = self.composite_indices(&edited, fps, width, &indices, &is_cancelled)?;
            if frames.is_empty() {
                continue;
            }
            if is_cancelled() {
                return Err("estimate cancelled".into());
            }
            let (window_bytes, key_bytes) = measure(&frames)?;
            windows.push((window_bytes, key_bytes, frames.len()));
        }
        if is_cancelled() {
            return Err("estimate cancelled".into());
        }
        Ok(estimate_delta_total_bytes(&windows, total, MOTION_FUDGE))
    }

    /// Number of frames the output timeline (after trim + speed) emits at `fps`.
    fn output_frame_count(&self, edited: &Edited, fps: u32) -> Result<usize, String> {
        let project = edited.project.as_ref().ok_or("no recording")?;
        let (_, span, regions, cuts) = out_mapping(project);
        let d_out = output_duration(span, &regions, &cuts);
        Ok(((d_out * f64::from(fps)).ceil() as usize).max(1))
    }

    /// Composite specific output-timeline frame indices (honoring trim + speed regions),
    /// at most `width` wide (the size the export would render them at).
    fn composite_indices(
        &self,
        edited: &Edited,
        fps: u32,
        width: Option<u32>,
        indices: &[usize],
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<Vec<RgbaImage>, String> {
        let compositor = self.compositor.as_ref().ok_or("no GPU compositor")?;
        let project = edited.project.as_ref().ok_or("no recording")?;
        self.sync_backdrop(compositor, &project.frame);
        self.sync_pointer(compositor, project.cursor.as_ref());
        let track = edited.track.as_ref().ok_or("no recording")?;
        let store = edited.frames.as_ref().ok_or("no frames")?;
        if store.is_empty() {
            return Err("no frames".into());
        }

        let (out_w, out_h) = project.output_dims();
        let (out_w, out_h) = scaled_dims(out_w, out_h, width, false);
        let bg = background_fill(&project.frame);
        let (t0, span, regions, cuts) = out_mapping(project);
        let timeline = TimelineMap::new(span, &regions, &cuts);
        let d_out = timeline.output_duration();
        // The caller detached `edited`, so the camera track is opened here rather than cached.
        let dir = self
            .current_recovery
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let cam_frames = crate::camera::frames_for(project, dir.as_deref());
        let cam_frames = cam_frames.map(Arc::new);

        let mut images = Vec::with_capacity(indices.len());
        let mut prev_key: Option<(FrameKey, RgbaImage)> = None;
        for &i in indices {
            if is_cancelled() {
                return Err("estimate cancelled".into());
            }
            let t_out = (i as f64 / f64::from(fps)).min(d_out);
            let t_src = t0 + timeline.output_to_source(t_out);
            let idx = nearest_idx(store.recs(), self.clock, edited.start_qpc, t_src)
                .ok_or("no frames")?;
            let pixels_id = store.pixels_id_at(idx).ok_or("no frames")?;
            let scene = build_scene_with_fps(project, track, out_w, out_h, t_src, f64::from(fps));
            let cam_idx = cam_frames
                .as_deref()
                .and_then(|cf| scene.camera.and_then(|b| cf.index_at(b.t)));
            if let Some((pk, prev_img)) = &prev_key {
                if pk.matches(pixels_id, cam_idx, &scene) {
                    images.push(prev_img.clone());
                    continue;
                }
            }
            let frame = store.frame(idx)?;
            let cam = cam_idx.and_then(|_| crate::camera::frame_for(&scene, cam_frames.as_deref()));
            let rgba = compositor.composite_scene(
                &frame.bgra,
                Some(frame.pixels_id),
                frame.width,
                frame.height,
                out_w,
                out_h,
                &scene,
                bg,
                cam.as_deref().map(Decoded::image),
            );
            let img = RgbaImage::new(out_w, out_h, rgba);
            prev_key = Some((
                FrameKey {
                    pixels_id,
                    cam_idx,
                    scene,
                },
                img.clone(),
            ));
            images.push(img);
        }
        Ok(images)
    }

    /// Add a text label at normalized `(x, y)`, visible for ~3s from time `t`. Returns its id.
    pub fn add_text(&self, text: String, x: f64, y: f64, t: f64) -> Result<u32, String> {
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        snapshot(&mut edited, "");
        let project = Arc::make_mut(edited.project.as_mut().ok_or("no recording")?);
        let id = next_id(project);
        let range = TimeRange::with_fade(t, default_end(t, project.source.duration), 0.2);
        project.texts.push(TextAnnotation {
            id,
            text,
            pos: DVec2::new(x, y),
            font_size: 0.05,
            color: Color::WHITE,
            bold: true, // labels over video read best bold; toggleable in the inspector
            italic: false,
            background: false,
            font: String::new(),
            badge: false,
            range,
        });
        Ok(id)
    }

    /// Add a step marker (a numbered disc, the next number along) centered on normalized
    /// `(x, y)`, visible for ~3s from time `t`. Returns its id.
    pub fn add_step(&self, x: f64, y: f64, t: f64) -> Result<u32, String> {
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        snapshot(&mut edited, "");
        let project = Arc::make_mut(edited.project.as_mut().ok_or("no recording")?);
        let id = next_id(project);
        let range = TimeRange::with_fade(t, default_end(t, project.source.duration), 0.2);
        project.texts.push(TextAnnotation {
            id,
            text: next_step(project).to_string(),
            pos: DVec2::new(x, y),
            font_size: 0.03,
            color: Color::rgb(0.95, 0.25, 0.25),
            bold: true,
            italic: false,
            background: false,
            font: String::new(),
            badge: true,
            range,
        });
        Ok(id)
    }

    /// Add an arrow between normalized points, visible for ~3s from time `t`. Returns its id.
    pub fn add_arrow(&self, fx: f64, fy: f64, tx: f64, ty: f64, t: f64) -> Result<u32, String> {
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        snapshot(&mut edited, "");
        let project = Arc::make_mut(edited.project.as_mut().ok_or("no recording")?);
        let id = next_id(project);
        let range = TimeRange::with_fade(t, default_end(t, project.source.duration), 0.2);
        project.arrows.push(ArrowAnnotation {
            id,
            from: DVec2::new(fx, fy),
            to: DVec2::new(tx, ty),
            color: Color::rgb(0.95, 0.25, 0.25),
            thickness: 0.006,
            style: ArrowStyle::Arrow,
            curve: 0.0,
            range,
        });
        Ok(id)
    }

    /// Add a highlight box (normalized rect), visible for ~3s from time `t`. Returns its id.
    pub fn add_box(&self, x: f64, y: f64, w: f64, h: f64, t: f64) -> Result<u32, String> {
        self.add_highlight(x, y, w, h, t, HighlightShape::Rect)
    }

    /// Add an ellipse highlight inscribed in the normalized rect. Returns its id.
    pub fn add_ellipse(&self, x: f64, y: f64, w: f64, h: f64, t: f64) -> Result<u32, String> {
        self.add_highlight(x, y, w, h, t, HighlightShape::Ellipse)
    }

    fn add_highlight(
        &self,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
        t: f64,
        shape: HighlightShape,
    ) -> Result<u32, String> {
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        snapshot(&mut edited, "");
        let project = Arc::make_mut(edited.project.as_mut().ok_or("no recording")?);
        let id = next_id(project);
        let range = TimeRange::with_fade(t, default_end(t, project.source.duration), 0.2);
        project.highlights.push(HighlightBox {
            pixelate: false,
            id,
            rect: Rect::new(x, y, w, h),
            color: Color::rgb(1.0, 0.82, 0.1),
            thickness: 0.005,
            filled: false,
            shape,
            radius: 0.0,
            range,
        });
        Ok(id)
    }

    /// Add a translucent filled highlighter (marker-style) rectangle. Returns its id.
    pub fn add_highlighter(&self, x: f64, y: f64, w: f64, h: f64, t: f64) -> Result<u32, String> {
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        snapshot(&mut edited, "");
        let project = Arc::make_mut(edited.project.as_mut().ok_or("no recording")?);
        let id = next_id(project);
        let range = TimeRange::with_fade(t, default_end(t, project.source.duration), 0.2);
        project.highlights.push(HighlightBox {
            pixelate: false,
            id,
            rect: Rect::new(x, y, w, h),
            // Warm marker yellow at low opacity so content shows through.
            color: Color::rgba(1.0, 0.86, 0.18, 0.35),
            thickness: 0.005,
            filled: true,
            shape: HighlightShape::Rect,
            radius: 0.0,
            range,
        });
        Ok(id)
    }

    /// Add a spotlight: everything outside the normalized rect is dimmed. Returns its id.
    pub fn add_spotlight(&self, x: f64, y: f64, w: f64, h: f64, t: f64) -> Result<u32, String> {
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        snapshot(&mut edited, "");
        let project = Arc::make_mut(edited.project.as_mut().ok_or("no recording")?);
        let id = next_id(project);
        let range = TimeRange::with_fade(t, default_end(t, project.source.duration), 0.3);
        project.highlights.push(HighlightBox {
            pixelate: false,
            id,
            rect: Rect::new(x, y, w, h),
            color: Color::rgba(0.0, 0.0, 0.0, 0.6),
            thickness: 0.0,
            filled: true,
            shape: HighlightShape::Spotlight,
            radius: 0.0,
            range,
        });
        Ok(id)
    }

    /// Add an opaque redaction mask: the compositor forces a near-black fill regardless
    /// of styling, and the range uses hard edges (no fades) so masked content never
    /// leaks during a fade. Returns its id.
    pub fn add_mask(&self, x: f64, y: f64, w: f64, h: f64, t: f64) -> Result<u32, String> {
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        snapshot(&mut edited, "");
        let project = Arc::make_mut(edited.project.as_mut().ok_or("no recording")?);
        let id = next_id(project);
        let range = TimeRange::with_fade(t, default_end(t, project.source.duration), 0.0);
        project.highlights.push(HighlightBox {
            pixelate: false,
            id,
            rect: Rect::new(x, y, w, h),
            color: Color::rgb(0.04, 0.04, 0.05),
            thickness: 0.0,
            filled: true,
            shape: HighlightShape::Mask,
            radius: 0.0,
            range,
        });
        Ok(id)
    }

    /// Add a pen stroke through normalized `points` in `color`, `thickness` (a fraction of the
    /// output height) wide, visible for ~3s from time `t`. Returns its id.
    pub fn add_stroke(
        &self,
        points: &[[f64; 2]],
        color: Color,
        thickness: f32,
        t: f64,
    ) -> Result<u32, String> {
        if points.is_empty() {
            return Err("a stroke needs at least one point".into());
        }
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        snapshot(&mut edited, "");
        let project = Arc::make_mut(edited.project.as_mut().ok_or("no recording")?);
        let id = next_id(project);
        let range = TimeRange::with_fade(t, default_end(t, project.source.duration), 0.2);
        project.strokes.push(StrokeAnnotation {
            id,
            points: clamp_points(points),
            color,
            thickness: thickness.clamp(0.001, 0.05),
            range,
        });
        Ok(id)
    }

    /// Set (or clear) the normalized crop. Annotations live in OUTPUT-normalized space,
    /// so changing the crop rescales them by the output-dimension ratio and they keep
    /// their on-screen placement. Clearing via a full-frame rect is a no-op.
    pub fn set_crop(&self, crop: Option<CropRect>) -> Result<(), String> {
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        snapshot(&mut edited, "crop");
        let project = Arc::make_mut(edited.project.as_mut().ok_or("no recording")?);
        let (old_w, old_h) = project.output_dims();
        project.crop = crop.and_then(CropRect::sanitized);
        let (new_w, new_h) = project.output_dims();
        if (old_w != new_w || old_h != new_h) && old_w > 0 && old_h > 0 {
            let sx = f64::from(new_w) / f64::from(old_w);
            let sy = f64::from(new_h) / f64::from(old_h);
            for t in &mut project.texts {
                t.pos.x = (t.pos.x * sx).clamp(0.0, 1.0);
                t.pos.y = (t.pos.y * sy).clamp(0.0, 1.0);
            }
            for a in &mut project.arrows {
                a.from.x = (a.from.x * sx).clamp(0.0, 1.0);
                a.from.y = (a.from.y * sy).clamp(0.0, 1.0);
                a.to.x = (a.to.x * sx).clamp(0.0, 1.0);
                a.to.y = (a.to.y * sy).clamp(0.0, 1.0);
            }
            for h in &mut project.highlights {
                h.rect.x = (h.rect.x * sx).clamp(0.0, 1.0);
                h.rect.y = (h.rect.y * sy).clamp(0.0, 1.0);
                h.rect.w = (h.rect.w * sx).clamp(0.0, 1.0);
                h.rect.h = (h.rect.h * sy).clamp(0.0, 1.0);
            }
            for s in &mut project.strokes {
                for p in &mut s.points {
                    p.x = (p.x * sx).clamp(0.0, 1.0);
                    p.y = (p.y * sy).clamp(0.0, 1.0);
                }
            }
        }
        Ok(())
    }

    /// Re-run the automatic zoom planner over the persisted input log with click-driven
    /// zooms enabled at the requested strength, REPLACING the manual zoom list. Undoable
    /// like any edit. Returns the new segments.
    pub fn plan_zoom_auto(&self, amount: f64) -> Result<Vec<ZoomKeyframe>, String> {
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        snapshot(&mut edited, "zoomplan");
        let project = Arc::make_mut(edited.project.as_mut().ok_or("no recording")?);
        let duration = project.source.duration;
        let mut cfg = project.zoom_config;
        cfg.amount = amount.clamp(1.2, 4.0);
        cfg.auto_zoom_on_click = true;
        let zooms = plan_zooms(&project.events, duration, &cfg);
        project.zooms = zooms.clone();
        project.zoom_config = cfg;
        resimulate(&mut edited);
        Ok(zooms)
    }

    /// Snapshot everything the editor timeline binds to.
    pub fn clip_state(&self) -> Result<ClipState, String> {
        let edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        let project = edited.project.as_ref().ok_or("no recording")?;
        let (out_width, out_height) = project.output_dims();
        Ok(ClipState {
            name: project.display_name.clone(),
            duration: project.source.duration,
            trim: project.trim,
            speed_regions: project.speed_regions.clone(),
            cuts: project.cuts.clone(),
            zooms: project.zooms.clone(),
            show_clicks: project.show_clicks,
            click_style: project.click_style,
            show_keys: project.show_keys,
            frame_preset: match project.frame.padding {
                p if p <= 0.0 => "none",
                p if p < 0.06 => "subtle",
                _ => "studio",
            }
            .into(),
            background_preset: project
                .frame
                .background
                .preset_name()
                .unwrap_or_default()
                .into(),
            frame: FrameInfo::of(&project.frame),
            audio: project.audio.clone(),
            cursor: project.cursor.clone(),
            pointer_captured: project.pointer_captured,
            camera: project.camera,
            motion_blur: project.motion_blur,
            captions: project.captions.clone(),
            caption_style: project.caption_style,
            out_width,
            out_height,
            source_fps: edited
                .cached_fps
                .map_or(project.source.fps, |fps| fps.max(project.source.fps)),
        })
    }

    /// The loaded clip's webcam frames, opened on first use; `None` when it has no camera.
    fn camera_frames(&self) -> Option<Arc<crate::camera::Frames>> {
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        edited.project.as_ref()?.camera?;
        if edited.camera.is_none() {
            let dir = self
                .current_recovery
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()?;
            edited.camera = crate::camera::Frames::open(&dir).map(Arc::new);
        }
        edited.camera.clone()
    }

    /// Choose the webcam the next recording captures (`on` false: none; `device` `None`:
    /// the first camera).
    pub fn set_capture_camera(&self, on: bool, device: Option<String>) -> Result<(), String> {
        let choice = CameraChoice { on, device };
        *self.camera_choice.lock().unwrap_or_else(|e| e.into_inner()) = choice;
        Ok(())
    }

    /// Open (or close) the chosen webcam for the recording UI's live bubble. Opening takes
    /// a moment; the same camera then records without reopening. Ignored while recording.
    pub fn set_camera_preview(&self, on: bool) -> Result<(), String> {
        let recording = self
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        if recording {
            return Ok(());
        }
        let choice = self
            .camera_choice
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        self.camera
            .preview((on && choice.on).then_some(choice.device))
    }

    /// The live bubble's latest frame as JPEG bytes, if the camera is open.
    pub fn camera_preview_frame(&self) -> Option<Arc<Vec<u8>>> {
        self.camera.latest()
    }

    /// Set how the webcam bubble looks (shown, corner, size, shape, mirror).
    pub fn set_camera_overlay(&self, overlay: CameraOverlay) -> Result<(), String> {
        self.with_project("camera-overlay", |p| {
            let current = p.camera.ok_or("this take has no camera")?;
            p.camera = Some(CameraOverlay {
                offset: current.offset,
                ..overlay.clamped()
            });
            Ok(())
        })
    }

    /// Start a captions job: clear any old cancel request and hand out the flag that stops
    /// this one. Fails early when captions can't run here, or the clip has nothing to hear.
    pub fn captions_begin(&self) -> Result<Arc<AtomicBool>, String> {
        if !vuoom_captions::cpu_supported() {
            return Err(CAPTIONS_CPU.into());
        }
        let edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        let project = edited.project.as_ref().ok_or("no recording")?;
        speech_track(project).ok_or(NO_SPEECH_TRACK)?;
        self.captions_cancel.store(false, Ordering::SeqCst);
        Ok(Arc::clone(&self.captions_cancel))
    }

    /// Stop a caption download or transcription at its next check.
    pub fn cancel_captions(&self) {
        self.captions_cancel.store(true, Ordering::SeqCst);
    }

    /// Listen to the clip's narration with the speech model at `model` and replace its
    /// captions with what was said (one undo step). `language` is an ISO 639-1 code, or
    /// `None` to detect it. `progress` gets 0..=100. Takes seconds to minutes: call it on a
    /// blocking thread.
    pub fn generate_captions(
        &self,
        model: &Path,
        language: Option<String>,
        progress: impl FnMut(i32) + 'static,
        cancel: Arc<AtomicBool>,
    ) -> Result<Vec<Caption>, String> {
        let dir = self
            .current_recovery
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or("no recording")?;
        let track = {
            let edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
            let project = edited.project.as_ref().ok_or("no recording")?;
            speech_track(project).ok_or(NO_SPEECH_TRACK)?.clone()
        };
        let pcm = crate::audio::track_pcm(&dir, &track)?;
        let audio = vuoom_captions::to_16k_mono(&pcm);
        drop(pcm);
        let language = language.filter(|l| !l.is_empty() && l != "auto");
        let heard =
            vuoom_captions::transcribe(model, &audio, language.as_deref(), progress, cancel)?;
        tracing::info!(
            "captions: {} words, language {:?}",
            heard.words.len(),
            heard.language
        );
        let captions = to_captions(&vuoom_captions::group(&heard.words), track.offset);
        if captions.is_empty() {
            return Err("Vuoom didn't hear any speech in this take.".into());
        }
        // Listening takes minutes: if another clip was loaded or recorded meanwhile, these
        // captions belong to a clip that is gone, so don't put them on the new one.
        let still_loaded = self
            .current_recovery
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|now| *now == dir);
        if !still_loaded {
            return Err(CAPTIONS_CLIP_CHANGED.into());
        }
        self.with_project("", |p| {
            p.captions.clone_from(&captions);
            Ok(())
        })?;
        Ok(captions)
    }

    /// Add a caption at source time `t` (two seconds long, or up to the next caption), and
    /// return its id.
    pub fn add_caption(&self, t: f64, text: String) -> Result<u32, String> {
        let mut id = 0;
        self.with_project("", |p| {
            let duration = p.source.duration;
            let next = p
                .captions
                .iter()
                .map(|c| c.range.start)
                .filter(|&s| s > t + 0.2)
                .fold(duration, f64::min);
            id = p.captions.iter().map(|c| c.id).max().unwrap_or(0) + 1;
            let range = TimeRange::new(t, (t + 2.0).min(next).max(t + 0.2));
            p.captions.push(Caption { id, text, range });
            sort_captions(p);
            Ok(())
        })?;
        Ok(id)
    }

    /// Change a caption's words. A typing run is one undo step.
    pub fn set_caption_text(&self, id: u32, text: String) -> Result<(), String> {
        self.with_project(&format!("caption-text-{id}"), |p| {
            caption_mut(p, id)?.text = text;
            Ok(())
        })
    }

    /// Move or resize a caption (source seconds). A drag is one undo step.
    pub fn set_caption_range(&self, id: u32, start: f64, end: f64) -> Result<(), String> {
        self.with_project(&format!("caption-range-{id}"), |p| {
            let duration = p.source.duration;
            let start = start.clamp(0.0, (duration - 0.1).max(0.0));
            let end = end.clamp(start + 0.1, duration.max(start + 0.1));
            caption_mut(p, id)?.range = TimeRange::new(start, end);
            sort_captions(p);
            Ok(())
        })
    }

    /// Remove one caption.
    pub fn delete_caption(&self, id: u32) -> Result<(), String> {
        self.with_project("", |p| {
            let before = p.captions.len();
            p.captions.retain(|c| c.id != id);
            if p.captions.len() == before {
                return Err("no such caption".into());
            }
            Ok(())
        })
    }

    /// Remove every caption.
    pub fn clear_captions(&self) -> Result<(), String> {
        self.with_project("", |p| {
            p.captions.clear();
            Ok(())
        })
    }

    /// Set how captions look (shown, size, top or bottom). Slider drags are one undo step.
    pub fn set_caption_style(&self, style: CaptionStyle) -> Result<(), String> {
        self.with_project("caption-style", |p| {
            p.caption_style = style.clamped();
            Ok(())
        })
    }

    /// Save the captions as a SubRip (`.srt`) file timed to the exported video: trimmed,
    /// with cuts and speed-ups applied.
    pub fn export_srt(&self, path: &Path) -> Result<(), String> {
        let project = {
            let edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
            edited.project.as_ref().ok_or("no recording")?.clone()
        };
        let cues = output_cues(&project);
        if cues.is_empty() {
            return Err("There are no captions in the part of the video that plays.".into());
        }
        std::fs::write(path, vuoom_captions::srt::srt(&cues))
            .map_err(|e| format!("couldn't save the captions: {e}"))
    }

    /// Set how the next take starts out (click ripples, keystrokes, frame, noise removal).
    pub fn set_take_defaults(&self, defaults: TakeDefaults) -> Result<(), String> {
        *self.take_defaults.lock().unwrap_or_else(|e| e.into_inner()) = defaults;
        Ok(())
    }

    /// Toggle motion blur on zooms and pans (preview and export).
    pub fn set_motion_blur(&self, on: bool) -> Result<(), String> {
        self.with_project("", |p| {
            p.motion_blur = on;
            Ok(())
        })
    }

    /// Toggle click ripples (drawn in both the preview and the exported GIF).
    pub fn set_show_clicks(&self, on: bool) -> Result<(), String> {
        self.with_project("", |p| {
            p.show_clicks = on;
            Ok(())
        })
    }

    /// How clicks are shown: the animation, its color, size and speed (preview and export).
    pub fn set_click_style(&self, style: ClickStyle) -> Result<(), String> {
        self.with_project("click-style", |p| {
            p.click_style = style.clamped();
            Ok(())
        })
    }

    /// The look a new take's smooth pointer starts with: the one last chosen in the editor.
    fn new_pointer_style(&self) -> CursorStyle {
        let defaults = self.take_defaults.lock().unwrap_or_else(|e| e.into_inner());
        defaults.pointer_style()
    }

    /// Toggle the keystroke overlay (shortcut chips at the bottom of the frame).
    pub fn set_show_keys(&self, on: bool) -> Result<(), String> {
        self.with_project("", |p| {
            p.show_keys = on;
            Ok(())
        })
    }

    /// Apply a framing preset: `"none"` (edge-to-edge), `"subtle"` (slim dark mat), or
    /// `"studio"` (generous light mat + shadow). The compositor renders padding, rounded
    /// corners and shadow; preview and export both honor it.
    pub fn set_frame_preset(&self, preset: &str) -> Result<(), String> {
        self.with_project("", |p| {
            p.frame = frame_for_preset(preset, &p.frame.background);
            Ok(())
        })
    }

    /// Set the backdrop behind/around a framed recording to a named preset (see
    /// [`Background::preset`], gradients like `graphite`/`slate`/`teal`, plus `solid`). The
    /// compositor renders it into both the preview and the export; one undo step per pick.
    pub fn set_background_preset(&self, name: &str) -> Result<(), String> {
        let bg = Background::preset(name).ok_or("unknown background preset")?;
        self.with_project("", |p| {
            p.frame.background = bg;
            Ok(())
        })
    }

    /// Set the frame values directly: padding (0..0.2), corner radius (0..0.08) and shadow
    /// strength (0..1). Slider drags stream this, so a run coalesces into one undo step. The
    /// first time padding appears on the default black backdrop, a graphite gradient is
    /// seeded (as the presets do) so the padded area doesn't read as a void.
    pub fn set_frame_style(
        &self,
        padding: f64,
        corner_radius: f64,
        shadow: f64,
    ) -> Result<(), String> {
        self.with_project("frame-style", |p| {
            let padding = padding.clamp(0.0, 0.2);
            if padding > 0.0 && p.frame.background == Background::Solid(Color::BLACK) {
                if let Some(bg) = Background::preset("graphite") {
                    p.frame.background = bg;
                }
            }
            p.frame.padding = padding;
            p.frame.corner_radius = corner_radius.clamp(0.0, 0.08);
            p.frame.shadow.strength = shadow.clamp(0.0, 1.0);
            Ok(())
        })
    }

    /// Use the picture at `path` (any format Windows can read) as the backdrop behind a
    /// framed recording. The picture is read first, so a file that isn't one is refused.
    pub fn set_background_image(&self, path: &str) -> Result<(), String> {
        load_backdrop(path)?;
        self.invalidate_preview();
        self.with_project("", |p| {
            p.frame.background = Background::Image {
                path: path.to_owned(),
            };
            Ok(())
        })
    }

    /// Keep the compositor's backdrop picture in step with the project's backdrop: load the
    /// picture when it changes, drop it when the backdrop isn't one. A picture that can no
    /// longer be read (moved, deleted) draws as black, and the log says why.
    fn sync_backdrop(&self, compositor: &Compositor, frame: &FrameStyle) {
        let want = match &frame.background {
            Background::Image { path } => Some(path.as_str()),
            _ => None,
        };
        let mut held = self.backdrop_path.lock().unwrap_or_else(|e| e.into_inner());
        if held.as_deref() == want {
            return;
        }
        match want.map(load_backdrop) {
            Some(Ok((w, h, px))) => compositor.set_backdrop_image(Some((&px, w, h))),
            Some(Err(e)) => {
                tracing::warn!("backdrop picture: {e}");
                compositor.set_backdrop_image(None);
            }
            None => compositor.set_backdrop_image(None),
        }
        *held = want.map(str::to_owned);
    }

    /// Set a custom backdrop: a solid color, or a two-color gradient at `angle` degrees
    /// when `to` is given. Colors are 0..1 RGB.
    pub fn set_background_custom(
        &self,
        from: [f32; 3],
        to: Option<[f32; 3]>,
        angle: f64,
    ) -> Result<(), String> {
        self.with_project("bg-custom", |p| {
            p.frame.background = match to {
                Some(t) => Background::Gradient {
                    from: rgb01(from),
                    to: rgb01(t),
                    angle_deg: angle.rem_euclid(360.0),
                },
                None => Background::Solid(rgb01(from)),
            };
            Ok(())
        })
    }

    /// Set the trim range (seconds). A range covering the whole clip clears the trim.
    pub fn set_trim(&self, start: f64, end: f64) -> Result<(), String> {
        // Handle drags stream this per pointer event, coalesce a run into one undo step.
        self.with_project("trim", |p| {
            let d = p.source.duration;
            let s = start.clamp(0.0, d);
            let e = end.clamp(0.0, d);
            if e - s < 0.2 {
                return Err("trim range too short".into());
            }
            p.trim = if s <= 1e-6 && e >= d - 1e-6 {
                None
            } else {
                Some(Trim { start: s, end: e })
            };
            Ok(())
        })
    }

    /// Detect idle stretches (no clicks/keys/scrolls for `MIN_GAP` seconds) and mark them
    /// to play at `factor`×. Replaces any existing speed regions; returns the new list.
    pub fn auto_speed(&self, factor: f64) -> Result<Vec<SpeedRegion>, String> {
        /// An idle gap must be at least this long (s) to be worth skimming.
        const MIN_GAP: f64 = 2.5;
        /// Keep normal speed for a beat after the last action / before the next one.
        const LEAD: f64 = 0.6;
        const TAIL: f64 = 0.4;

        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        snapshot(&mut edited, "");
        let project = Arc::make_mut(edited.project.as_mut().ok_or("no recording")?);
        let d = project.source.duration;
        let factor = factor.clamp(1.5, 16.0);

        let mut marks: Vec<f64> = project
            .events
            .iter()
            .filter(|e| e.is_activity())
            .map(InputEvent::t)
            .collect();
        marks.sort_by(f64::total_cmp);

        let mut regions = Vec::new();
        let mut prev = 0.0_f64;
        for m in marks.into_iter().chain(std::iter::once(d)) {
            if m - prev >= MIN_GAP {
                let start = (prev + LEAD).max(0.0);
                let end = (m - TAIL).min(d);
                if end - start > 0.5 {
                    regions.push(SpeedRegion { start, end, factor });
                }
            }
            prev = prev.max(m);
        }
        project.speed_regions = regions.clone();
        Ok(regions)
    }

    /// Remove all speed regions (play everything at 1×).
    pub fn clear_speed(&self) -> Result<(), String> {
        self.with_project("", |p| {
            p.speed_regions.clear();
            Ok(())
        })
    }

    /// Manually mark `[start, end]` to play at `factor`×. Returns the updated, sorted list.
    pub fn add_speed_region(
        &self,
        start: f64,
        end: f64,
        factor: f64,
    ) -> Result<Vec<SpeedRegion>, String> {
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        snapshot(&mut edited, "");
        let project = Arc::make_mut(edited.project.as_mut().ok_or("no recording")?);
        let d = project.source.duration;
        let s = start.min(end).clamp(0.0, (d - 0.2).max(0.0));
        let e = end.max(start).clamp(s + 0.2, d.max(s + 0.2));
        project.speed_regions.push(SpeedRegion {
            start: s,
            end: e,
            factor: factor.clamp(1.25, 16.0),
        });
        sort_speed(&mut project.speed_regions);
        Ok(project.speed_regions.clone())
    }

    /// Retime / re-level the speed region at `index`. Returns the updated, sorted list.
    pub fn update_speed_region(
        &self,
        index: usize,
        start: f64,
        end: f64,
        factor: f64,
    ) -> Result<Vec<SpeedRegion>, String> {
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        // Drags/scrubs can stream this per pointer event, coalesce a run into one undo step.
        snapshot(&mut edited, &format!("speed:{index}"));
        let project = Arc::make_mut(edited.project.as_mut().ok_or("no recording")?);
        let d = project.source.duration;
        let s = start.min(end).clamp(0.0, (d - 0.2).max(0.0));
        let e = end.max(start).clamp(s + 0.2, d.max(s + 0.2));
        let r = project
            .speed_regions
            .get_mut(index)
            .ok_or("no such speed region")?;
        *r = SpeedRegion {
            start: s,
            end: e,
            factor: factor.clamp(1.25, 16.0),
        };
        sort_speed(&mut project.speed_regions);
        Ok(project.speed_regions.clone())
    }

    /// Delete the speed region at `index`. Returns the updated list.
    pub fn delete_speed_region(&self, index: usize) -> Result<Vec<SpeedRegion>, String> {
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        snapshot(&mut edited, "");
        let project = Arc::make_mut(edited.project.as_mut().ok_or("no recording")?);
        if index >= project.speed_regions.len() {
            return Err("no such speed region".into());
        }
        project.speed_regions.remove(index);
        Ok(project.speed_regions.clone())
    }

    /// Remove `[start, end]` from the output entirely. Returns the updated, sorted list.
    pub fn add_cut(&self, start: f64, end: f64) -> Result<Vec<Trim>, String> {
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        snapshot(&mut edited, "");
        let project = Arc::make_mut(edited.project.as_mut().ok_or("no recording")?);
        let d = project.source.duration;
        let s = start.min(end).clamp(0.0, (d - 0.1).max(0.0));
        let e = end.max(start).clamp(s + 0.1, d.max(s + 0.1));
        project.cuts.push(Trim { start: s, end: e });
        sort_cuts(&mut project.cuts);
        Ok(project.cuts.clone())
    }

    /// Retime the cut at `index`. Returns the updated, sorted list.
    pub fn update_cut(&self, index: usize, start: f64, end: f64) -> Result<Vec<Trim>, String> {
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        // Drags/scrubs can stream this per pointer event, coalesce a run into one undo step.
        snapshot(&mut edited, &format!("cut:{index}"));
        let project = Arc::make_mut(edited.project.as_mut().ok_or("no recording")?);
        let d = project.source.duration;
        let s = start.min(end).clamp(0.0, (d - 0.1).max(0.0));
        let e = end.max(start).clamp(s + 0.1, d.max(s + 0.1));
        let c = project.cuts.get_mut(index).ok_or("no such cut")?;
        *c = Trim { start: s, end: e };
        sort_cuts(&mut project.cuts);
        Ok(project.cuts.clone())
    }

    /// Restore the cut at `index` (the section plays again). Returns the updated list.
    pub fn delete_cut(&self, index: usize) -> Result<Vec<Trim>, String> {
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        snapshot(&mut edited, "");
        let project = Arc::make_mut(edited.project.as_mut().ok_or("no recording")?);
        if index >= project.cuts.len() {
            return Err("no such cut".into());
        }
        project.cuts.remove(index);
        Ok(project.cuts.clone())
    }

    /// Insert a manual zoom segment at time `t` and re-simulate the camera.
    /// Returns the updated segment list.
    pub fn add_zoom(&self, t: f64) -> Result<Vec<ZoomKeyframe>, String> {
        self.insert_zoom(t, ZoomMode::Auto, None)
    }

    /// Insert a zoom at time `t` aimed at the normalized point (`x`, `y`) at `amount` (the
    /// editor's zoom tool: a click aims at a spot, a drag frames an area). One undo step.
    pub fn add_zoom_aimed(
        &self,
        t: f64,
        x: f64,
        y: f64,
        amount: f64,
    ) -> Result<Vec<ZoomKeyframe>, String> {
        let pos = DVec2::new(x.clamp(0.0, 1.0), y.clamp(0.0, 1.0));
        let amount = amount.clamp(MIN_AIMED_ZOOM, MAX_AIMED_ZOOM);
        self.insert_zoom(t, ZoomMode::Manual { pos }, Some(amount))
    }

    /// Insert a zoom segment at `t` (the recording's zoom strength when `amount` is `None`).
    fn insert_zoom(
        &self,
        t: f64,
        mode: ZoomMode,
        amount: Option<f64>,
    ) -> Result<Vec<ZoomKeyframe>, String> {
        const DEFAULT_LEN: f64 = 2.0;
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        snapshot(&mut edited, "");
        let project = Arc::make_mut(edited.project.as_mut().ok_or("no recording")?);
        let d = project.source.duration;
        let start = t.clamp(0.0, (d - vuoom_zoom::MIN_LEN).max(0.0));
        let end = (start + DEFAULT_LEN).clamp(
            start + vuoom_zoom::MIN_LEN,
            d.max(start + vuoom_zoom::MIN_LEN),
        );
        // If zoom was recorded "off" (amount 1.0), a manual segment still needs a real zoom.
        let recorded = if project.zoom_config.amount > 1.05 {
            project.zoom_config.amount
        } else {
            1.8
        };
        let kf = ZoomKeyframe {
            start,
            end,
            amount: amount.unwrap_or(recorded),
            mode,
            edge_snap_ratio: project.zoom_config.edge_snap_ratio,
            style: ZoomStyle::default(),
        };
        if vuoom_zoom::insert_sorted(&mut project.zooms, kf).is_none() {
            return Err("no room for a zoom segment here".into());
        }
        let zooms = project.zooms.clone();
        resimulate(&mut edited);
        Ok(zooms)
    }

    /// Retime / re-level the zoom segment at `index` and re-simulate the camera.
    /// Returns the updated segment list.
    pub fn update_zoom(
        &self,
        index: usize,
        start: f64,
        end: f64,
        amount: f64,
    ) -> Result<Vec<ZoomKeyframe>, String> {
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        // Drags/scrubs can stream this per pointer event, coalesce a run into one undo step.
        snapshot(&mut edited, &format!("zoom:{index}"));
        let project = Arc::make_mut(edited.project.as_mut().ok_or("no recording")?);
        let d = project.source.duration;
        if !vuoom_zoom::resize(&mut project.zooms, index, start, end, d) {
            return Err("no such zoom segment".into());
        }
        if let Some(kf) = project.zooms.get_mut(index) {
            kf.amount = amount.clamp(1.1, 4.0);
        }
        vuoom_zoom::sort_by_start(&mut project.zooms);
        let zooms = project.zooms.clone();
        resimulate(&mut edited);
        Ok(zooms)
    }

    /// Set how the zoom segment at `index` picks its focus: `Some((x, y))` holds a fixed
    /// normalized point, `None` follows the cursor. Returns the updated segment list.
    pub fn set_zoom_focus(
        &self,
        index: usize,
        focus: Option<(f64, f64)>,
    ) -> Result<Vec<ZoomKeyframe>, String> {
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        // Focus dragging streams per pointer event, coalesce a run into one undo step.
        snapshot(&mut edited, &format!("focus:{index}"));
        let project = Arc::make_mut(edited.project.as_mut().ok_or("no recording")?);
        let kf = project.zooms.get_mut(index).ok_or("no such zoom segment")?;
        kf.mode = match focus {
            Some((x, y)) => ZoomMode::Manual {
                pos: DVec2::new(x.clamp(0.0, 1.0), y.clamp(0.0, 1.0)),
            },
            None => ZoomMode::Auto,
        };
        let zooms = project.zooms.clone();
        resimulate(&mut edited);
        Ok(zooms)
    }

    /// Set the easing "feel" preset of the zoom segment at `index` and re-simulate.
    /// Returns the updated segment list. Preset picks are discrete (one undo step each).
    pub fn set_zoom_style(
        &self,
        index: usize,
        style: ZoomStyle,
    ) -> Result<Vec<ZoomKeyframe>, String> {
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        // A preset click is a single deliberate change, one undo step, never coalesced.
        snapshot(&mut edited, "");
        let project = Arc::make_mut(edited.project.as_mut().ok_or("no recording")?);
        let kf = project.zooms.get_mut(index).ok_or("no such zoom segment")?;
        kf.style = style;
        let zooms = project.zooms.clone();
        resimulate(&mut edited);
        Ok(zooms)
    }

    /// Remove every zoom segment (undoable as one step); returns the now-empty list.
    pub fn clear_zooms(&self) -> Result<Vec<ZoomKeyframe>, String> {
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        snapshot(&mut edited, "");
        let project = Arc::make_mut(edited.project.as_mut().ok_or("no recording")?);
        project.zooms.clear();
        resimulate(&mut edited);
        Ok(Vec::new())
    }

    /// Delete the zoom segment at `index` and re-simulate the camera.
    /// Returns the updated segment list.
    pub fn delete_zoom(&self, index: usize) -> Result<Vec<ZoomKeyframe>, String> {
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        snapshot(&mut edited, "");
        let project = Arc::make_mut(edited.project.as_mut().ok_or("no recording")?);
        vuoom_zoom::remove(&mut project.zooms, index).ok_or("no such zoom segment")?;
        let zooms = project.zooms.clone();
        resimulate(&mut edited);
        Ok(zooms)
    }

    /// Snapshot every annotation for the editor overlay.
    pub fn annotations(&self) -> Result<AnnotationSet, String> {
        let edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        let project = edited.project.as_ref().ok_or("no recording")?;
        Ok(AnnotationSet {
            texts: project.texts.clone(),
            arrows: project.arrows.clone(),
            highlights: project.highlights.clone(),
            strokes: project.strokes.clone(),
        })
    }

    /// Move/edit a text label. `None` fields keep their current value.
    #[allow(clippy::too_many_arguments)]
    pub fn update_text(
        &self,
        id: u32,
        x: Option<f64>,
        y: Option<f64>,
        text: Option<String>,
        font_size: Option<f32>,
        bold: Option<bool>,
        italic: Option<bool>,
        background: Option<bool>,
        font: Option<String>,
    ) -> Result<(), String> {
        // Typing, the size slider, and position drags all fire per keystroke / per pointer
        // event, coalesce each run into one undo step. Style toggles stay discrete.
        let tag = if text.is_some() {
            format!("text:{id}")
        } else if font_size.is_some() {
            format!("font:{id}")
        } else if x.is_some() || y.is_some() {
            format!("geo:text:{id}")
        } else {
            String::new()
        };
        self.with_project(&tag, |p| {
            let a = p
                .texts
                .iter_mut()
                .find(|a| a.id == id)
                .ok_or("no such text")?;
            if let Some(x) = x {
                a.pos.x = x.clamp(0.0, 1.0);
            }
            if let Some(y) = y {
                a.pos.y = y.clamp(0.0, 1.0);
            }
            if let Some(t) = text {
                a.text = t;
            }
            if let Some(fs) = font_size {
                a.font_size = fs.clamp(0.01, 0.5);
            }
            if let Some(b) = bold {
                a.bold = b;
            }
            if let Some(i) = italic {
                a.italic = i;
            }
            if let Some(bg) = background {
                a.background = bg;
            }
            if let Some(f) = font {
                a.font = f;
            }
            Ok(())
        })
    }

    /// Move an arrow's endpoints.
    pub fn update_arrow(&self, id: u32, fx: f64, fy: f64, tx: f64, ty: f64) -> Result<(), String> {
        // Geometry edits can stream during a drag, coalesce a run into one undo step.
        self.with_project(&format!("geo:arrow:{id}"), |p| {
            let a = p
                .arrows
                .iter_mut()
                .find(|a| a.id == id)
                .ok_or("no such arrow")?;
            a.from = DVec2::new(fx.clamp(0.0, 1.0), fy.clamp(0.0, 1.0));
            a.to = DVec2::new(tx.clamp(0.0, 1.0), ty.clamp(0.0, 1.0));
            Ok(())
        })
    }

    /// Move/resize a highlight box.
    pub fn update_box(&self, id: u32, x: f64, y: f64, w: f64, h: f64) -> Result<(), String> {
        // Geometry edits can stream during a drag, coalesce a run into one undo step.
        self.with_project(&format!("geo:box:{id}"), |p| {
            let b = p
                .highlights
                .iter_mut()
                .find(|b| b.id == id)
                .ok_or("no such box")?;
            b.rect = Rect::new(x.clamp(0.0, 1.0), y.clamp(0.0, 1.0), w.max(0.0), h.max(0.0));
            Ok(())
        })
    }

    /// Replace a pen stroke's path (moving or resizing it).
    pub fn update_stroke(&self, id: u32, points: &[[f64; 2]]) -> Result<(), String> {
        if points.is_empty() {
            return Err("a stroke needs at least one point".into());
        }
        // Geometry edits can stream during a drag, coalesce a run into one undo step.
        self.with_project(&format!("geo:stroke:{id}"), |p| {
            let s = p
                .strokes
                .iter_mut()
                .find(|s| s.id == id)
                .ok_or("no such stroke")?;
            s.points = clamp_points(points);
            Ok(())
        })
    }

    /// Tint any annotation (text, arrow, box, or stroke) by id.
    pub fn set_annotation_color(&self, id: u32, r: f64, g: f64, b: f64) -> Result<(), String> {
        let (r, g, b) = (r as f32, g as f32, b as f32);
        // The color picker streams values while dragging, coalesce into one undo step.
        // Preserve each element's current alpha so recoloring a highlighter keeps its opacity.
        self.with_project(&format!("color:{id}"), |p| {
            if let Some(a) = p.texts.iter_mut().find(|a| a.id == id) {
                a.color = Color::rgba(r, g, b, a.color.a);
            } else if let Some(a) = p.arrows.iter_mut().find(|a| a.id == id) {
                a.color = Color::rgba(r, g, b, a.color.a);
            } else if let Some(a) = p.highlights.iter_mut().find(|a| a.id == id) {
                a.color = Color::rgba(r, g, b, a.color.a);
            } else if let Some(a) = p.strokes.iter_mut().find(|a| a.id == id) {
                a.color = Color::rgba(r, g, b, a.color.a);
            } else {
                return Err("no such annotation".into());
            }
            Ok(())
        })
    }

    /// Set the alpha (0..1) of any annotation's color, backs the opacity slider.
    pub fn set_annotation_opacity(&self, id: u32, a: f64) -> Result<(), String> {
        let alpha = (a as f32).clamp(0.0, 1.0);
        self.with_project(&format!("opacity:{id}"), |p| {
            if let Some(x) = p.texts.iter_mut().find(|x| x.id == id) {
                x.color = x.color.with_alpha(alpha);
            } else if let Some(x) = p.arrows.iter_mut().find(|x| x.id == id) {
                x.color = x.color.with_alpha(alpha);
            } else if let Some(x) = p.highlights.iter_mut().find(|x| x.id == id) {
                x.color = x.color.with_alpha(alpha);
            } else if let Some(x) = p.strokes.iter_mut().find(|x| x.id == id) {
                x.color = x.color.with_alpha(alpha);
            } else {
                return Err("no such annotation".into());
            }
            Ok(())
        })
    }

    /// Switch a highlight between rectangle and ellipse.
    pub fn set_highlight_shape(&self, id: u32, ellipse: bool) -> Result<(), String> {
        self.with_project(&format!("shape:{id}"), |p| {
            let b = p
                .highlights
                .iter_mut()
                .find(|b| b.id == id)
                .ok_or("no such highlight")?;
            b.shape = if ellipse {
                HighlightShape::Ellipse
            } else {
                HighlightShape::Rect
            };
            Ok(())
        })
    }

    /// Set an arrow's head style: "arrow" (single), "line" (none), or "double" (both ends).
    pub fn set_arrow_style(&self, id: u32, style: &str) -> Result<(), String> {
        self.with_project(&format!("arrowstyle:{id}"), |p| {
            let a = p
                .arrows
                .iter_mut()
                .find(|a| a.id == id)
                .ok_or("no such arrow")?;
            a.style = match style {
                "line" => ArrowStyle::Line,
                "double" => ArrowStyle::DoubleArrow,
                _ => ArrowStyle::Arrow,
            };
            Ok(())
        })
    }

    /// Restyle an arrow or highlight: stroke thickness (fraction of output height) and,
    /// for highlights, filled vs outlined. `None` fields keep their current value.
    pub fn set_annotation_style(
        &self,
        id: u32,
        thickness: Option<f64>,
        filled: Option<bool>,
        radius: Option<f64>,
        curve: Option<f64>,
    ) -> Result<(), String> {
        // The thickness slider streams values while dragging, coalesce per element.
        self.with_project(&format!("style:{id}"), |p| {
            let th = thickness.map(|t| (t as f32).clamp(0.001, 0.05));
            let rad = radius.map(|r| (r as f32).clamp(0.0, HighlightBox::MAX_RADIUS));
            if let Some(a) = p.arrows.iter_mut().find(|a| a.id == id) {
                if let Some(t) = th {
                    a.thickness = t;
                }
                if let Some(c) = curve {
                    let most = ArrowAnnotation::MAX_CURVE;
                    a.curve = (c as f32).clamp(-most, most);
                }
                return Ok(());
            }
            if let Some(b) = p.highlights.iter_mut().find(|b| b.id == id) {
                if let Some(t) = th {
                    b.thickness = t;
                }
                if let Some(f) = filled {
                    b.filled = f;
                }
                if let Some(r) = rad {
                    b.radius = r;
                }
                return Ok(());
            }
            if let Some(s) = p.strokes.iter_mut().find(|s| s.id == id) {
                if let Some(t) = th {
                    s.thickness = t;
                }
                return Ok(());
            }
            Err("no such arrow, highlight or stroke".into())
        })
    }

    /// Whether a hide mask pixelates what it covers, rather than blacking it out.
    pub fn set_mask_pixelate(&self, id: u32, pixelate: bool) -> Result<(), String> {
        self.with_project("", |p| {
            let mask = p.highlights.iter_mut().find(|h| h.id == id);
            mask.ok_or("no such mask")?.pixelate = pixelate;
            Ok(())
        })
    }

    /// Retime any annotation (text, arrow, or box): set when it appears/disappears.
    pub fn update_annotation_range(&self, id: u32, start: f64, end: f64) -> Result<(), String> {
        // Timeline band drags stream this per pointer event, coalesce into one undo step.
        self.with_project(&format!("range:{id}"), |p| {
            let d = p.source.duration;
            let s = start.clamp(0.0, (d - 0.1).max(0.0));
            let e = end.clamp(s + 0.1, d.max(s + 0.1));
            let range = p
                .texts
                .iter_mut()
                .find(|a| a.id == id)
                .map(|a| &mut a.range)
                .or_else(|| {
                    p.arrows
                        .iter_mut()
                        .find(|a| a.id == id)
                        .map(|a| &mut a.range)
                })
                .or_else(|| {
                    p.highlights
                        .iter_mut()
                        .find(|a| a.id == id)
                        .map(|a| &mut a.range)
                })
                .or_else(|| {
                    p.strokes
                        .iter_mut()
                        .find(|a| a.id == id)
                        .map(|a| &mut a.range)
                })
                .ok_or("no such annotation")?;
            range.start = s;
            range.end = e;
            // Keep fades sane if the window shrank below the fade lengths.
            let span = e - s;
            range.fade_in = range.fade_in.min(span / 2.0);
            range.fade_out = range.fade_out.min(span / 2.0);
            Ok(())
        })
    }

    /// Set how long an annotation takes to fade in and out (seconds, clamped to half its
    /// on-screen window each). `0` is a hard cut.
    pub fn set_annotation_fades(&self, id: u32, fade_in: f64, fade_out: f64) -> Result<(), String> {
        self.with_project(&format!("fades:{id}"), |p| {
            let range = p
                .texts
                .iter_mut()
                .find(|a| a.id == id)
                .map(|a| &mut a.range)
                .or_else(|| {
                    p.arrows
                        .iter_mut()
                        .find(|a| a.id == id)
                        .map(|a| &mut a.range)
                })
                .or_else(|| {
                    p.highlights
                        .iter_mut()
                        .find(|a| a.id == id)
                        .map(|a| &mut a.range)
                })
                .or_else(|| {
                    p.strokes
                        .iter_mut()
                        .find(|a| a.id == id)
                        .map(|a| &mut a.range)
                })
                .ok_or("no such annotation")?;
            let half = ((range.end - range.start) / 2.0).max(0.0);
            range.fade_in = fade_in.clamp(0.0, half);
            range.fade_out = fade_out.clamp(0.0, half);
            Ok(())
        })
    }

    /// Duplicate any annotation: same style and timing, nudged down-right so the copy is
    /// visible next to the original. Returns the new id.
    pub fn duplicate_annotation(&self, id: u32) -> Result<u32, String> {
        const NUDGE: f64 = 0.03;
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        snapshot(&mut edited, "");
        let project = Arc::make_mut(edited.project.as_mut().ok_or("no recording")?);
        let new_id = next_id(project);
        if let Some(t) = project.texts.iter().find(|t| t.id == id).cloned() {
            let mut c = t;
            c.id = new_id;
            c.pos = (c.pos + DVec2::splat(NUDGE)).clamp(DVec2::ZERO, DVec2::ONE);
            project.texts.push(c);
            return Ok(new_id);
        }
        if let Some(a) = project.arrows.iter().find(|a| a.id == id).copied() {
            let mut c = a;
            c.id = new_id;
            c.from = (c.from + DVec2::splat(NUDGE)).clamp(DVec2::ZERO, DVec2::ONE);
            c.to = (c.to + DVec2::splat(NUDGE)).clamp(DVec2::ZERO, DVec2::ONE);
            project.arrows.push(c);
            return Ok(new_id);
        }
        if let Some(b) = project.highlights.iter().find(|b| b.id == id).copied() {
            let mut c = b;
            c.id = new_id;
            c.rect.x = (c.rect.x + NUDGE).clamp(0.0, 1.0);
            c.rect.y = (c.rect.y + NUDGE).clamp(0.0, 1.0);
            project.highlights.push(c);
            return Ok(new_id);
        }
        if let Some(mut c) = project.strokes.iter().find(|s| s.id == id).cloned() {
            c.id = new_id;
            for p in &mut c.points {
                *p = (*p + DVec2::splat(NUDGE)).clamp(DVec2::ZERO, DVec2::ONE);
            }
            project.strokes.push(c);
            return Ok(new_id);
        }
        Err("no such annotation".into())
    }

    /// Paste a set of copied annotation snapshots at time `at`. The set is re-anchored so the
    /// EARLIEST copied annotation starts at `at`, preserving every item's relative time offset
    /// and its duration (each item's end is clamped to the clip end, so a paste near the tail
    /// only shortens what overflows). Geometry and style are kept verbatim. Fresh ids are
    /// assigned; the whole paste is one snapshot → one undo step. Returns the new items
    /// (kind + id) in paste order so the UI can select them.
    pub fn paste_annotations(
        &self,
        items: Vec<PasteItem>,
        at: f64,
    ) -> Result<Vec<PastedRef>, String> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        snapshot(&mut edited, "");
        let project = Arc::make_mut(edited.project.as_mut().ok_or("no recording")?);
        let d = project.source.duration;
        // The earliest copied start anchors to the playhead; every other item keeps its offset
        // relative to that earliest, so the set's internal timing is preserved.
        let earliest = items
            .iter()
            .map(|it| match it {
                PasteItem::Text(t) => t.range.start,
                PasteItem::Arrow(a) => a.range.start,
                PasteItem::Box(b) => b.range.start,
                PasteItem::Stroke(s) => s.range.start,
            })
            .fold(f64::INFINITY, f64::min);
        // Re-anchor a range onto [0, d]: preserve duration, clamp the end to the clip, and keep
        // fades sane if the window ended up shorter than them.
        let reanchor = |range: &mut TimeRange| {
            let dur = (range.end - range.start).max(0.1);
            let s = (at + (range.start - earliest)).clamp(0.0, (d - 0.1).max(0.0));
            let e = (s + dur).min(d.max(s + 0.1));
            range.start = s;
            range.end = e;
            let span = e - s;
            range.fade_in = range.fade_in.min(span / 2.0);
            range.fade_out = range.fade_out.min(span / 2.0);
        };
        let mut refs = Vec::with_capacity(items.len());
        for item in items {
            let id = next_id(project);
            match item {
                PasteItem::Text(mut t) => {
                    t.id = id;
                    reanchor(&mut t.range);
                    project.texts.push(t);
                    refs.push(PastedRef {
                        kind: "text".into(),
                        id,
                    });
                }
                PasteItem::Arrow(mut a) => {
                    a.id = id;
                    reanchor(&mut a.range);
                    project.arrows.push(a);
                    refs.push(PastedRef {
                        kind: "arrow".into(),
                        id,
                    });
                }
                PasteItem::Box(mut b) => {
                    b.id = id;
                    reanchor(&mut b.range);
                    project.highlights.push(b);
                    refs.push(PastedRef {
                        kind: "box".into(),
                        id,
                    });
                }
                PasteItem::Stroke(mut s) => {
                    s.id = id;
                    reanchor(&mut s.range);
                    project.strokes.push(s);
                    refs.push(PastedRef {
                        kind: "stroke".into(),
                        id,
                    });
                }
            }
        }
        Ok(refs)
    }

    /// Move an annotation within its own type's Vec, changing its stacking order. `dir` is one
    /// of `"forward"` / `"backward"` / `"front"` / `"back"`.
    ///
    /// Stacking is per-type in BOTH renderers (highlights below arrows below texts, fixed), so
    /// this only reorders an item relative to its own kind, the order the canvas overlay and
    /// the export compositor both honour by iterating each Vec front-to-back (later = on top).
    /// A no-op at a boundary (already front/back) succeeds without recording an undo step.
    pub fn reorder_annotation(&self, id: u32, dir: &str) -> Result<(), String> {
        // Locate the item's Vec + current index without holding the snapshot yet, so a no-op
        // move at a boundary leaves the undo history untouched.
        fn index_of<T>(v: &[T], id: u32, get: impl Fn(&T) -> u32) -> Option<usize> {
            v.iter().position(|x| get(x) == id)
        }
        // Compute the destination index for `dir` within a Vec of length `len`, or `None` when
        // the move is a no-op (already at the boundary).
        fn target(dir: &str, i: usize, len: usize) -> Result<Option<usize>, String> {
            match dir {
                "forward" => Ok((i + 1 < len).then_some(i + 1)),
                "backward" => Ok((i > 0).then_some(i - 1)),
                "front" => Ok((i + 1 < len).then_some(len - 1)),
                "back" => Ok((i > 0).then_some(0)),
                other => Err(format!("bad reorder dir: {other}")),
            }
        }
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        let project = edited.project.as_ref().ok_or("no recording")?;
        // Find which Vec owns the id and where the move lands. `None` target → boundary no-op.
        let plan: Option<(u8, usize, usize)> =
            if let Some(i) = index_of(&project.texts, id, |t| t.id) {
                target(dir, i, project.texts.len())?.map(|j| (0, i, j))
            } else if let Some(i) = index_of(&project.arrows, id, |a| a.id) {
                target(dir, i, project.arrows.len())?.map(|j| (1, i, j))
            } else if let Some(i) = index_of(&project.highlights, id, |h| h.id) {
                target(dir, i, project.highlights.len())?.map(|j| (2, i, j))
            } else if let Some(i) = index_of(&project.strokes, id, |s| s.id) {
                target(dir, i, project.strokes.len())?.map(|j| (3, i, j))
            } else {
                return Err("no such annotation".into());
            };
        let Some((kind, i, j)) = plan else {
            return Ok(()); // already at the boundary, nothing to do
        };
        snapshot(&mut edited, "");
        let project = Arc::make_mut(edited.project.as_mut().ok_or("no recording")?);
        // Remove-then-insert moves the item to `j` and shifts everything between, preserving the
        // relative order of the rest (a plain swap would only work for adjacent moves).
        match kind {
            0 => {
                let item = project.texts.remove(i);
                project.texts.insert(j, item);
            }
            1 => {
                let item = project.arrows.remove(i);
                project.arrows.insert(j, item);
            }
            2 => {
                let item = project.highlights.remove(i);
                project.highlights.insert(j, item);
            }
            _ => {
                let item = project.strokes.remove(i);
                project.strokes.insert(j, item);
            }
        }
        Ok(())
    }

    /// Delete any annotation (text, arrow, or box) by id. `tag` is the undo-coalesce key
    /// (see [`snapshot`]): empty for a discrete single delete, a shared non-empty value to
    /// fold a whole group delete into one undo step.
    pub fn delete_annotation(&self, id: u32, tag: &str) -> Result<(), String> {
        self.with_project(tag, |p| {
            p.texts.retain(|a| a.id != id);
            p.arrows.retain(|a| a.id != id);
            p.highlights.retain(|a| a.id != id);
            p.strokes.retain(|a| a.id != id);
            Ok(())
        })
    }

    /// Set the loaded project's persisted display title (supports undo & recovery autosave).
    pub fn set_project_name(&self, name: &str) -> Result<Option<String>, String> {
        let trimmed = name.trim();
        let next = (!trimmed.is_empty()).then(|| trimmed.to_string());
        self.with_project("", |p| {
            p.display_name = next.clone();
            Ok(())
        })?;
        Ok(next)
    }

    /// Update only the persisted `display_name` in a closed `.vuoom` bundle's manifest
    /// without loading or rewriting its frames.
    pub fn rename_project_bundle(&self, dir: &Path, name: &str) -> Result<Option<String>, String> {
        let trimmed = name.trim();
        let next = (!trimmed.is_empty()).then(|| trimmed.to_string());
        let mut project = bundle::read_manifest(dir)?;
        project.display_name = next.clone();
        let json = project.to_json().map_err(|e| e.to_string())?;
        let manifest = dir.join("project.json");
        let tmp = dir.join("project.json.renaming");
        std::fs::write(&tmp, json).map_err(|e| format!("couldn't rename project: {e}"))?;
        if let Err(e) = std::fs::rename(&tmp, &manifest) {
            // Windows rejects `rename` over an existing file; fall back to direct atomic swap.
            let backup = dir.join("project.json.old");
            let _ = std::fs::remove_file(&backup);
            if let Err(e2) = std::fs::rename(&manifest, &backup) {
                let _ = std::fs::remove_file(&tmp);
                return Err(format!("couldn't rename project: {e} ({e2})"));
            }
            if let Err(e2) = std::fs::rename(&tmp, &manifest) {
                let _ = std::fs::rename(&backup, &manifest);
                let _ = std::fs::remove_file(&tmp);
                return Err(format!("couldn't rename project: {e2}"));
            }
            let _ = std::fs::remove_file(&backup);
        }
        Ok(next)
    }

    /// Save the recording as a `dir.vuoom` bundle: the project manifest plus the lossless,
    /// compressed frame store (`frames/frames.raw` + `frames/index.bin`). Reopenable with
    /// [`Self::open_bundle`], which also still reads the older one-PNG-per-frame bundles.
    pub fn save_bundle(&self, dir: &Path) -> Result<(), String> {
        self.save_bundle_impl(dir).map_err(|e| {
            tracing::error!(dir = %dir.display(), "saving bundle failed: {e}");
            e
        })
    }

    fn save_bundle_impl(&self, dir: &Path) -> Result<(), String> {
        // Snapshot the project + the store's location under a short lock, then release it so
        // the file copy below never freezes scrubbing/editing. An edit that lands mid-save just
        // means the bundle captures the pre-edit project, a self-consistent snapshot.
        let (project, start_qpc) = {
            let edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
            edited.frames.as_ref().ok_or("no recording")?;
            (
                edited.project.as_ref().ok_or("no recording")?.clone(),
                edited.start_qpc,
            )
        };
        let src = self
            .current_recovery
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or("no recording")?;
        // Nothing is written until the drive has room for the whole project, and the new
        // save goes into a folder beside `dir` that is swapped in once complete: a save cut
        // off half way (full disk, crash) never touches an earlier save of this project.
        let staging = bundle::sibling(dir, "saving")?;
        if let Some(free) = frame_store::free_space_bytes(&staging) {
            let need = frame_store::dir_size(&src);
            bundle::check_space(free, need, "save this project")?;
        }
        let _ = std::fs::remove_dir_all(&staging);
        if let Err(e) = self.write_bundle(&project, start_qpc, &src, &staging) {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(e);
        }
        bundle::swap_in(&staging, dir)?;
        frame_store::mark_kept(&src);
        Ok(())
    }

    /// Write a complete project folder at `dir`: the compressed frame store copied
    /// byte-for-byte (not re-encoded) with its timestamps rebased to a portable 10 MHz
    /// timebase, the audio and camera tracks, then the manifest.
    fn write_bundle(
        &self,
        project: &Project,
        start_qpc: i64,
        src: &Path,
        dir: &Path,
    ) -> Result<(), String> {
        let frames_dir = dir.join("frames");
        std::fs::create_dir_all(&frames_dir).map_err(|e| e.to_string())?;
        let freq = i128::from(self.clock.freq().max(1));
        frame_store::copy_store(src, &frames_dir, |q| {
            (i128::from(q - start_qpc) * i128::from(BUNDLE_TIMEBASE) / freq) as i64
        })?;
        crate::audio::copy_tracks(src, &dir.join("audio"), &project.audio)?;
        crate::camera::copy_track(src, &dir.join("camera"))?;
        let json = project.to_json().map_err(|e| e.to_string())?;
        let manifest = dir.join("project.json");
        std::fs::write(&manifest, json).map_err(|e| e.to_string())
    }

    /// Open a `.vuoom` bundle saved by [`Self::save_bundle`]: decode the frames, re-simulate
    /// the camera from the persisted events, and repopulate the editor. Returns a summary.
    /// A bundle that can't be opened leaves the current clip as it was.
    pub fn open_bundle(&self, dir: &Path) -> Result<RecordingSummary, String> {
        self.open_bundle_impl(dir).map_err(|e| {
            tracing::error!(dir = %dir.display(), "opening bundle failed: {e}");
            e
        })
    }

    fn open_bundle_impl(&self, dir: &Path) -> Result<RecordingSummary, String> {
        let project = bundle::read_manifest(dir)?;
        let frames_dir = dir.join("frames");
        if frame_store::has_store(&frames_dir) {
            return self.open_store_bundle(project, dir);
        }
        if !frames_dir.join("index.json").is_file() {
            return Err("This project's frames are missing, so it can't be opened.".into());
        }
        self.open_png_bundle(project, &frames_dir)
    }

    /// The scratch dir an open copies into: the one the current clip isn't reading from,
    /// emptied. Opening never writes where the current clip lives, so a failed open leaves
    /// it playable.
    fn scratch_for_open(&self) -> PathBuf {
        let current = self
            .current_recovery
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let target = frame_store::free_scratch_dir(current.as_deref());
        let _ = std::fs::remove_dir_all(&target);
        target
    }

    /// Open a bundle whose frames are a compressed store (see [`Self::save_bundle`]): one
    /// file copy into a scratch dir, timestamps rebased onto this run's clock.
    fn open_store_bundle(
        &self,
        project: Project,
        bundle_dir: &Path,
    ) -> Result<RecordingSummary, String> {
        // Check the frames before copying anything. A store cut short opens with the frames
        // that read back cleanly, and says so.
        let frames_dir = bundle_dir.join("frames");
        let readable = FrameStore::open(&frames_dir)?.len();
        let total = frame_store::record_count(&frames_dir);
        if readable == 0 {
            return Err("This project has no readable frames, so it can't be opened.".into());
        }
        let mut warning = None;
        if readable < total {
            warning = Some(format!(
                "Only {readable} of {total} frames could be read, the end is missing."
            ));
        }
        let target = self.scratch_for_open();
        if let Some(free) = frame_store::free_space_bytes(&target) {
            let need = frame_store::dir_size(bundle_dir);
            bundle::check_space(free, need, "open this project")?;
        }
        let base = self.clock.now();
        let store = match self.copy_bundle_in(&project, bundle_dir, &target, base) {
            Ok(store) => store,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&target);
                return Err(e);
            }
        };
        let mut summary = self.install_opened(project, store, target, base)?;
        summary.warning = warning;
        Ok(summary)
    }

    /// Copy a bundle's frames, audio and camera track into the scratch dir `target`, frame
    /// timestamps rebased onto this run's clock at `base`.
    fn copy_bundle_in(
        &self,
        project: &Project,
        bundle_dir: &Path,
        target: &Path,
        base: i64,
    ) -> Result<FrameStore, String> {
        let freq = i128::from(self.clock.freq());
        frame_store::copy_store(&bundle_dir.join("frames"), target, |t| {
            base + (i128::from(t) * freq / i128::from(BUNDLE_TIMEBASE)) as i64
        })?;
        crate::audio::copy_tracks(&bundle_dir.join("audio"), target, &project.audio)?;
        crate::camera::copy_track(&bundle_dir.join("camera"), target)?;
        let store = FrameStore::open(target)?;
        if let Ok(json) = project.to_json() {
            let _ = std::fs::write(frame_store::project_path(target), json);
        }
        Ok(store)
    }

    /// Open a bundle from an older build: one PNG per frame, listed in `frames/index.json`.
    /// A frame that can't be read (a save cut off by a full disk) is skipped, not fatal.
    fn open_png_bundle(
        &self,
        project: Project,
        frames_dir: &Path,
    ) -> Result<RecordingSummary, String> {
        let list = frames_dir.join("index.json");
        let text = std::fs::read_to_string(&list).map_err(|e| e.to_string())?;
        let index: Vec<FrameIndex> = serde_json::from_str(&text).map_err(|e| e.to_string())?;

        let freq = self.clock.freq();
        let base = self.clock.now(); // fresh epoch; frame qpc is re-based onto it

        // Decode into a scratch store, NOT a rotated recording session, so opening a bundle
        // never buries the last recording's recoverable take. One frame in memory at a time.
        let target = self.scratch_for_open();
        let mut writer = FrameWriter::create(target.clone())?;
        let mut skipped = 0;
        for fi in &index {
            let img = match read_png(&frames_dir.join(format!("{:05}.png", fi.n))) {
                Ok(img) => img,
                Err(e) => {
                    tracing::warn!(frame = fi.n, "skipping an unreadable frame: {e}");
                    skipped += 1;
                    continue;
                }
            };
            let pushed = writer.push(CapturedFrame {
                width: fi.w,
                height: fi.h,
                bgra: swizzle_rb(&img.pixels), // RGBA on disk -> BGRA in memory
                qpc: base + (fi.t * freq as f64) as i64,
                dirty: None,
            });
            if let Err(e) = pushed {
                drop(writer);
                let _ = std::fs::remove_dir_all(&target);
                return Err(e);
            }
        }
        let store = match writer.finish() {
            Ok(store) if !store.is_empty() => store,
            Ok(empty) => {
                drop(empty);
                let _ = std::fs::remove_dir_all(&target);
                return Err("This project has no readable frames, so it can't be opened.".into());
            }
            Err(e) => {
                let _ = std::fs::remove_dir_all(&target);
                return Err(e);
            }
        };
        if let Ok(json) = project.to_json() {
            let _ = std::fs::write(frame_store::project_path(&target), json);
        }
        let mut summary = self.install_opened(project, store, target, base)?;
        if skipped > 0 {
            summary.warning = Some(format!("{skipped} unreadable frames were skipped."));
        }
        Ok(summary)
    }

    /// Make an opened bundle's frames + project the current clip, then free the scratch dir
    /// the previous clip read from (when that was an opened bundle too).
    fn install_opened(
        &self,
        project: Project,
        store: FrameStore,
        dir: PathBuf,
        base: i64,
    ) -> Result<RecordingSummary, String> {
        let previous = self
            .current_recovery
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(dir.clone());
        let track = simulate(
            &project.events,
            &project.zooms,
            project.source.duration,
            project.source.fps.max(1.0),
            &project.zoom_config,
        );
        let summary = RecordingSummary {
            duration: project.source.duration,
            frames: store.len(),
            zooms: project.zooms.len(),
            auto_zooms: false,
            warning: None,
        };
        self.install_edited(store, project, track, base);
        // The previous clip's file handles went with it: drop its scratch copy (gigabytes).
        if let Some(prev) = previous.filter(|p| *p != dir && frame_store::is_scratch(p)) {
            let _ = std::fs::remove_dir_all(prev);
        }
        Ok(summary)
    }

    /// Write the current project, edits included, next to its frames so crash recovery
    /// brings back the edits and not just the raw take. Written to a temp file and renamed
    /// over the manifest, so a crash mid-write never leaves a torn one.
    pub fn persist_edits(&self) -> Result<(), String> {
        let project = {
            let edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
            Arc::clone(edited.project.as_ref().ok_or("no recording")?)
        };
        let dir = self
            .current_recovery
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or("no recording")?;
        // Serialize outside the `edited` lock so autosave never stalls seeks or edits.
        let json = project.to_json().map_err(|e| e.to_string())?;
        let path = frame_store::project_path(&dir);
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, json).map_err(|e| format!("autosave: {e}"))?;
        std::fs::rename(&tmp, &path).map_err(|e| format!("autosave: {e}"))
    }

    /// Whether a recoverable session (frames + manifest from a crash or accidental close)
    /// is sitting in the recovery directory. Returns its duration in seconds.
    pub fn recovery_available(&self) -> Option<f64> {
        // The most recent recoverable session that isn't the one already loaded in the editor.
        let active = self
            .current_recovery
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let dir = frame_store::latest_recoverable(active.as_deref())?;
        let json = std::fs::read_to_string(frame_store::project_path(&dir)).ok()?;
        let project = Project::from_json(&json).ok()?;
        let store = FrameStore::open(&dir).ok()?;
        if store.is_empty() {
            return None;
        }
        // A crash mid-recording leaves only the startup placeholder manifest (duration 0);
        // derive the real length from the frames that survived so the recents card is honest.
        Some(if project.source.duration > 0.0 {
            project.source.duration
        } else {
            store_duration(&store, self.clock)
        })
    }

    /// How long (s) the earlier take is that the next recording would delete although it
    /// was never saved or exported. `None` when starting a recording loses nothing.
    pub fn take_at_risk(&self) -> Option<f64> {
        let dir = frame_store::take_at_risk()?;
        let json = std::fs::read_to_string(frame_store::project_path(&dir)).ok()?;
        let project = Project::from_json(&json).ok()?;
        if project.source.duration > 0.0 {
            return Some(project.source.duration);
        }
        // A take cut off by a crash has only its placeholder manifest: measure the frames.
        let store = FrameStore::open(&dir).ok()?;
        (!store.is_empty()).then(|| store_duration(&store, self.clock))
    }

    /// Reload the session left in the recovery directory (last recording + its edits as
    /// of stop time). Returns a summary like `stop_recording`.
    pub fn recover_session(&self) -> Result<RecordingSummary, String> {
        self.recover_session_impl().map_err(|e| {
            tracing::error!("recovering session failed: {e}");
            e
        })
    }

    fn recover_session_impl(&self) -> Result<RecordingSummary, String> {
        let active = self
            .current_recovery
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let dir =
            frame_store::latest_recoverable(active.as_deref()).ok_or("no recoverable session")?;
        let mut project = Project::from_json(
            &std::fs::read_to_string(frame_store::project_path(&dir))
                .map_err(|e| format!("no recoverable session: {e}"))?,
        )
        .map_err(|e| e.to_string())?;
        let store = FrameStore::open(&dir)?;
        let first = *store.recs().first().ok_or("no recoverable session")?;

        // The stored QPC stamps all come from the crashed session, so they stay mutually
        // consistent; anchoring the epoch on the first frame reproduces the timeline
        // (within the first frame's capture latency).
        let start_qpc = first.qpc;
        crate::audio::recover(&dir, &mut project, start_qpc);
        crate::camera::recover(&dir, &mut project, start_qpc);

        // A take recovered from a hard crash carries only the startup placeholder manifest,
        // no real dimensions or duration (and no post-processed events/zooms). Rebuild the
        // source metadata from the frames that survived so the clip is actually openable. A
        // cleanly stopped session already has these filled in, so leave those untouched.
        if project.source.duration <= 0.0 || project.source.width == 0 {
            let duration = store_duration(&store, self.clock);
            project.source.width = first.w;
            project.source.height = first.h;
            project.source.duration = duration;
            // Older crash manifests lacked the recording rate.
            if project.source.fps <= 0.0 {
                project.source.fps = recorded_fps(store.recs(), self.clock).unwrap_or(60.0);
            }
        }

        let track = simulate(
            &project.events,
            &project.zooms,
            project.source.duration,
            project.source.fps.max(1.0),
            &project.zoom_config,
        );
        let summary = RecordingSummary {
            duration: project.source.duration,
            frames: store.len(),
            zooms: project.zooms.len(),
            auto_zooms: false,
            warning: None,
        };
        // The recovered take is now the loaded clip, so later recovery checks skip it and
        // surface the *previous* session instead.
        *self
            .current_recovery
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(dir);
        self.install_edited(store, project, track, start_qpc);
        Ok(summary)
    }

    /// Bytes held under the recovery root and how many recording sessions those bytes back,
    /// for the storage readout. Cheap (walks the two-or-three recovery dirs).
    pub fn recovery_storage(&self) -> (u64, usize) {
        frame_store::recovery_usage()
    }

    /// Delete all stored recovery data except the store backing the currently-loaded clip.
    /// Returns the bytes freed. Rejected while a recording is running, the active take streams
    /// into its recovery dir, so deleting anything mid-record risks corrupting it.
    pub fn clear_recovery_storage(&self) -> Result<u64, String> {
        if self
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
        {
            return Err("Can't clear storage while recording.".into());
        }
        // Keep the current clip's store (the opened bundle's scratch dir or a recovered take),
        // so clearing never pulls the frames out from under the editor.
        let keep = self
            .current_recovery
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        Ok(frame_store::clear_recovery(keep.as_deref()))
    }

    /// Run `f` against the editable project, recording an undo snapshot first.
    /// `tag` controls undo coalescing, see [`snapshot`].
    fn with_project<F>(&self, tag: &str, f: F) -> Result<(), String>
    where
        F: FnOnce(&mut Project) -> Result<(), String>,
    {
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        snapshot(&mut edited, tag);
        let project = Arc::make_mut(edited.project.as_mut().ok_or("no recording")?);
        f(project)
    }

    /// Revert the most recent edit. Returns `false` if there is nothing to undo.
    pub fn undo(&self) -> Result<bool, String> {
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        let Some((_, prev)) = edited.undo.pop() else {
            return Ok(false);
        };
        if let Some(cur) = edited.project.replace(prev) {
            edited.redo.push(cur);
        }
        resimulate(&mut edited);
        Ok(true)
    }

    /// Re-apply the most recently undone edit. Returns `false` if there is nothing to redo.
    pub fn redo(&self) -> Result<bool, String> {
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        let Some(next) = edited.redo.pop() else {
            return Ok(false);
        };
        if let Some(cur) = edited.project.replace(next) {
            edited.undo.push((String::new(), cur));
        }
        resimulate(&mut edited);
        Ok(true)
    }
}

/// The narrowest the editor's preview is composited, however small its panel is.
const PREVIEW_MIN_WIDTH: u32 = 64;

/// `out_w`x`out_h` scaled down to at most `max_w` wide (never up), keeping its shape.
/// With `even`, both sides come out even, as H.264 needs.
fn scaled_dims(out_w: u32, out_h: u32, max_w: Option<u32>, even: bool) -> (u32, u32) {
    let (w, h) = match max_w.filter(|&w| w > 0 && w < out_w) {
        Some(w) => {
            let (ow, oh) = (u64::from(out_w), u64::from(out_h));
            let h = (oh * u64::from(w) + ow / 2) / ow;
            (w, (h as u32).max(1))
        }
        None => (out_w, out_h),
    };
    if even {
        ((w & !1).max(2), (h & !1).max(2))
    } else {
        (w, h)
    }
}

/// Normal recording rates are explicit. Re-estimate only for older projects
/// whose frame counts or timings produced a nonstandard rate. Uneven refresh
/// intervals must not promote a 24 fps recording to a 30 fps export.
fn legacy_rate_estimate(fps: f64, recs: &[FrameRec], clock: Clock) -> Option<f64> {
    if matches!(fps, 24.0 | 30.0 | 60.0) {
        None
    } else {
        recorded_fps(recs, clock)
    }
}

/// The frame rate a take was recorded at, from the gaps between its frames.
///
/// Frames only arrive when the screen changes, so dividing the count by the length says how
/// busy the screen was, not the rate: a 60 fps take of a mostly still screen comes out under
/// 10, and zooms exported at that rate stutter. The gaps while the screen was changing are
/// the rate, and the short end of them is that. Checks a few thousand gaps at most.
fn recorded_fps(recs: &[FrameRec], clock: Clock) -> Option<f64> {
    const MAX_GAPS: usize = 4096;
    let step = (recs.len() / MAX_GAPS).max(1);
    let mut gaps: Vec<f64> = recs
        .windows(2)
        .step_by(step)
        .map(|w| clock.seconds_between(w[0].qpc, w[1].qpc))
        .filter(|&gap| gap > 0.0)
        .collect();
    gaps.sort_by(f64::total_cmp);
    // A quarter of the way in: past the pairs of frames that came close together.
    let gap = *gaps.get(gaps.len() / 4)?;
    Some((1.0 / gap).round().clamp(1.0, 240.0))
}

/// Recording length (s) implied by the stored frames' QPC span. Rebuilds the source
/// duration when recovering a crashed take whose manifest is only the startup placeholder.
fn store_duration(store: &FrameStore, clock: Clock) -> f64 {
    match (store.recs().first(), store.recs().last()) {
        (Some(a), Some(b)) => clock.seconds_between(a.qpc, b.qpc),
        _ => 0.0,
    }
}

/// Index of the latest stored frame captured at or before `t` seconds from `start_qpc`
/// (sample-and-hold, falling back to frame `0` before the first frame).
///
/// Using sample-and-hold rather than nearest-neighbour guarantees a future desktop frame
/// never appears ahead of the pointer or click ripple at time `t`.
fn nearest_idx(recs: &[FrameRec], clock: Clock, start_qpc: i64, t: f64) -> Option<usize> {
    if recs.is_empty() {
        return None;
    }
    // Use relative integer ticks so high uptime on macOS (1 GHz mach_absolute_time > 2^53)
    // never loses sub-millisecond precision in f64.
    let target_rel = (t * clock.freq() as f64).round() as i64;
    let after = recs.partition_point(|r| r.qpc.saturating_sub(start_qpc) <= target_rel);
    Some(after.saturating_sub(1))
}

/// Export-paced variant of [`nearest_idx`] with a tiny forward-snap tolerance (<= 3 ms at
/// 60 fps) so 59.94 Hz displays and ±1-2 ms DWM capture jitter never trigger rhythmic
/// 1-frame freeze + 2-frame jump micro-stutter on smooth scrolling.
fn nearest_idx_paced(
    recs: &[FrameRec],
    clock: Clock,
    start_qpc: i64,
    t: f64,
    fps: u32,
) -> Option<usize> {
    if recs.is_empty() {
        return None;
    }
    let eps = (0.2 / f64::from(fps.max(1))).min(0.003);
    let target_rel = ((t + eps) * clock.freq() as f64).round() as i64;
    let after = recs.partition_point(|r| r.qpc.saturating_sub(start_qpc) <= target_rel);
    Some(after.saturating_sub(1))
}

/// Vuoom's own control chords, these drive the app, not the demo, so they must never render
/// as keystroke-overlay chips. Kept here next to `extract_key_taps` (the layer that builds
/// chips) and cross-referenced to their definitions so a future chord change updates both:
///   - the stop-recording hotkey (`hotkey.rs`), Ctrl+Shift+X unless rebound;
///   - the manual zoom chord (`zoom_chord.rs` / `normalize.rs`), Ctrl+Shift+Z unless rebound.
///
/// Matched on the chord's exact modifiers, like the triggers themselves
/// (`vuoom_input::Chord`). Suppressing the whole chord leaves no stray `Ctrl+Shift` chip
/// because bare modifiers never emit a tap on their own (they only set flags below).
fn is_app_control_chord(ctrl: bool, shift: bool, alt: bool, meta: bool, vk: u16) -> bool {
    let is = |chord: vuoom_input::Chord| chord.matches_with(ctrl, shift, alt, meta, vk);
    is(vuoom_input::zoom_chord()) || is(vuoom_input::stop_chord())
}

/// The changes of the real pointer's shape in the raw log, as source times: one entry per
/// change (a shape repeated in a row is one), clamped into the take. A pointer an app drew
/// itself is shown as the arrow.
fn extract_pointer_shapes(
    raw: &[RawEvent],
    clock: Clock,
    start_qpc: i64,
    duration: f64,
) -> Vec<PointerShapeAt> {
    use vuoom_input::{CursorKind, RawEventKind};

    let mut shapes: Vec<PointerShapeAt> = Vec::new();
    for e in raw {
        let RawEventKind::Cursor(kind) = e.kind else {
            continue;
        };
        let shape = match kind {
            CursorKind::Arrow | CursorKind::Other => PointerShape::Arrow,
            CursorKind::Text => PointerShape::Text,
            CursorKind::Hand => PointerShape::Hand,
            CursorKind::Cross => PointerShape::Cross,
            CursorKind::ResizeH => PointerShape::ResizeH,
            CursorKind::ResizeV => PointerShape::ResizeV,
            CursorKind::ResizeNwse => PointerShape::ResizeNwse,
            CursorKind::ResizeNesw => PointerShape::ResizeNesw,
            CursorKind::Move => PointerShape::Move,
        };
        let t = clock.seconds_between(start_qpc, e.qpc).clamp(0.0, duration);
        // The arrow is what a take starts with, and a repeat changes nothing.
        let current = shapes.last().map_or(PointerShape::Arrow, |s| s.shape);
        if shape != current {
            shapes.push(PointerShapeAt { t, shape });
        }
    }
    shapes
}

/// Turn the raw key log into overlay-worthy taps: modifier chords (`Ctrl+Shift+P`) and
/// standalone special keys (Enter, Esc, F-keys, arrows). Auto-repeat is coalesced. Vuoom's
/// own control chords (see `is_app_control_chord`) are dropped, they're app control, not
/// demo content.
fn extract_key_taps(raw: &[RawEvent], clock: Clock, start_qpc: i64, duration: f64) -> Vec<KeyTap> {
    use vuoom_input::{is_standalone, key_name, modifier, Modifier, RawEventKind};

    let (mut shift, mut ctrl, mut alt, mut win) = (false, false, false, false);
    let mut taps: Vec<KeyTap> = Vec::new();
    for e in raw {
        let down = match e.kind {
            RawEventKind::KeyDown(_) => true,
            RawEventKind::KeyUp(_) => false,
            _ => continue,
        };
        let vk = match e.kind {
            RawEventKind::KeyDown(vk) | RawEventKind::KeyUp(vk) => vk,
            _ => continue,
        };
        if let Some(m) = modifier(vk) {
            match m {
                Modifier::Shift => shift = down,
                Modifier::Ctrl => ctrl = down,
                Modifier::Alt => alt = down,
                Modifier::Win => win = down,
            }
            continue;
        }
        if !down {
            continue;
        }
        let t = clock.seconds_between(start_qpc, e.qpc);
        if t < 0.0 || t > duration {
            continue;
        }
        let Some(name) = key_name(vk) else { continue };
        if is_app_control_chord(ctrl, shift, alt, win, vk) {
            continue; // Vuoom's own stop / zoom chord, not demo content
        }
        let chord = ctrl || alt || win;
        if !chord && !is_standalone(vk) {
            continue; // plain typing, never labeled
        }
        // Named the way the platform's keyboards print them: Command and Option on a Mac.
        let (meta_name, alt_name) = if cfg!(target_os = "macos") {
            ("Cmd+", "Opt+")
        } else {
            ("Win+", "Alt+")
        };
        let mut label = String::new();
        if win {
            label.push_str(meta_name);
        }
        if ctrl {
            label.push_str("Ctrl+");
        }
        if alt {
            label.push_str(alt_name);
        }
        if shift && chord {
            label.push_str("Shift+");
        }
        label.push_str(name);
        // Coalesce key auto-repeat into the original press.
        if taps
            .last()
            .is_some_and(|p| p.label == label && t - p.t < 0.5)
        {
            continue;
        }
        taps.push(KeyTap { t, label });
    }
    taps
}

/// Place the capture region on the virtual desktop: offset the monitor-relative crop by the
/// captured monitor's origin, so cursor events (in virtual-desktop physical px, negative on
/// monitors left/above the primary) map into the same coordinate space. `None` crop = the
/// full monitor (`full_w`×`full_h`) at its origin.
fn compose_capture_region(
    mon_origin: (i32, i32),
    region: Option<CropRegion>,
    full_w: u32,
    full_h: u32,
) -> CaptureRegion {
    let (mx, my) = mon_origin;
    match region {
        // The size is the frames', not the request: a region that hung off the display was
        // clamped by the capture, and the pointer has to map onto what was recorded.
        Some(r) => CaptureRegion {
            x: mx + r.x as i32,
            y: my + r.y as i32,
            w: full_w as i32,
            h: full_h as i32,
        },
        None => CaptureRegion {
            x: mx,
            y: my,
            w: full_w as i32,
            h: full_h as i32,
        },
    }
}

/// Turn poll-detected Ctrl+Shift+Z presses into normalized zoom marks, merging them with the
/// hook-detected marks: presses outside `0.0..=duration` are dropped, and any poll press within
/// 0.3s of a `hook_mark_times` entry is discarded as a duplicate (the hook mark wins). Each
/// kept press maps its physical cursor position into the region's normalized `0.0..=1.0` space
/// (clamped when the cursor sat outside the captured region).
fn merge_poll_chord_marks(
    marks: &[ChordMark],
    hook_mark_times: &[f64],
    region: &CaptureRegion,
    clock: Clock,
    start_qpc: i64,
    duration: f64,
) -> Vec<InputEvent> {
    let mut out = Vec::new();
    for m in marks {
        let t = clock.seconds_between(start_qpc, m.qpc);
        if t < 0.0 || t > duration {
            continue;
        }
        if hook_mark_times.iter().any(|&h| (h - t).abs() < 0.3) {
            continue;
        }
        let pos = DVec2::new(
            (f64::from(m.x - region.x) / f64::from(region.w.max(1))).clamp(0.0, 1.0),
            (f64::from(m.y - region.y) / f64::from(region.h.max(1))).clamp(0.0, 1.0),
        );
        out.push(InputEvent::ZoomMark { t, pos });
    }
    out
}

/// Convert recorded pause spans (`(start_qpc, Option<end_qpc>)`; an open span = still paused
/// at stop) into sorted timeline cuts. Each span is clamped to the recording bounds
/// (`0.0..=duration`), an open span runs to `duration`, and spans shorter than 0.05s (a
/// pause/resume fat-finger) are dropped.
fn pauses_to_cuts(
    pauses: &[(i64, Option<i64>)],
    clock: Clock,
    start_qpc: i64,
    duration: f64,
) -> Vec<Trim> {
    let mut cuts: Vec<Trim> = pauses
        .iter()
        .filter_map(|&(s, e)| {
            let start = clock.seconds_between(start_qpc, s).max(0.0);
            let end = e
                .map_or(duration, |e| clock.seconds_between(start_qpc, e))
                .min(duration);
            (end - start > 0.05).then_some(Trim { start, end })
        })
        .collect();
    sort_cuts(&mut cuts);
    cuts
}

/// Keep speed regions in timeline order (the editor identifies them by sorted index).
fn sort_speed(regions: &mut [SpeedRegion]) {
    regions.sort_by(|a, b| a.start.total_cmp(&b.start));
}

/// Keep cuts in timeline order (the editor identifies them by sorted index).
fn sort_cuts(cuts: &mut [Trim]) {
    cuts.sort_by(|a, b| a.start.total_cmp(&b.start));
}

/// Recompute the camera track from the project's persisted events + (edited) zoom
/// segments, so preview and export reflect zoom edits immediately.
fn resimulate(edited: &mut Edited) {
    if let Some(p) = edited.project.as_ref() {
        edited.track = Some(Arc::new(simulate(
            &p.events,
            &p.zooms,
            p.source.duration,
            p.source.fps.max(1.0),
            &p.zoom_config,
        )));
    }
}

/// The output-timeline mapping inputs: the trim start `t0`, the trimmed span, and the
/// speed regions + cuts clipped and shifted into trim-local coordinates. An output time
/// maps to source time via `t0 + output_to_source(t_out, span, &regions, &cuts)`.
fn out_mapping(project: &Project) -> (f64, f64, Vec<SpeedRegion>, Vec<Trim>) {
    let (t0, t1) = project.active_range();
    let span = (t1 - t0).max(1e-6);
    let regions = project
        .speed_regions
        .iter()
        .filter_map(|r| {
            let s = r.start.max(t0);
            let e = r.end.min(t1);
            (e > s).then_some(SpeedRegion {
                start: s - t0,
                end: e - t0,
                factor: r.factor,
            })
        })
        .collect();
    let cuts = project
        .cuts
        .iter()
        .filter_map(|c| {
            let s = c.start.max(t0);
            let e = c.end.min(t1);
            (e > s).then_some(Trim {
                start: s - t0,
                end: e - t0,
            })
        })
        .collect();
    (t0, span, regions, cuts)
}

/// An opaque color from 0..1 RGB components, clamped into range.
fn rgb01(v: [f32; 3]) -> Color {
    let c = |x: f32| x.clamp(0.0, 1.0);
    Color::rgb(c(v[0]), c(v[1]), c(v[2]))
}

/// Resolve the project's backdrop into the compositor's [`BgFill`] (solid, linear 2-stop
/// gradient, picture backdrop, or GPU mip-blurred recording backdrop).
fn background_fill(frame: &FrameStyle) -> BgFill {
    let rgba = |c: Color| [c.r, c.g, c.b, c.a];
    match &frame.background {
        Background::Solid(c) => BgFill::Solid(rgba(*c)),
        Background::Gradient {
            from,
            to,
            angle_deg,
        } => {
            // Gradient axis as a unit vector in output UV space (y down). The compositor
            // projects each pixel onto it and normalizes across the frame, so `from` lands on
            // the corner the axis points away from and `to` on the corner it points toward.
            let rad = angle_deg.to_radians();
            BgFill::Gradient {
                color: rgba(*from),
                color2: rgba(*to),
                dir: [rad.cos() as f32, rad.sin() as f32],
            }
        }
        Background::Image { .. } => BgFill::Image,
        Background::Blur { radius } => BgFill::Blur {
            radius: *radius as f32,
        },
    }
}

/// The longest side a backdrop picture is kept at: sharp behind a 1440p export, and light
/// on memory.
const BACKDROP_MAX: u32 = 2560;

/// Read a backdrop picture (any format Windows can read) as BGRA, shrunk by a whole factor
/// until its longest side fits [`BACKDROP_MAX`].
fn load_backdrop(path: &str) -> Result<(u32, u32, Vec<u8>), String> {
    let bytes = std::fs::read(path).map_err(|e| format!("Can't open the picture: {e}"))?;
    let (w, h, px) = vuoom_camera::jpeg::decode_bgra(&bytes)
        .map_err(|_| "That file isn't a picture Vuoom can read.".to_string())?;
    let k = w.max(h).div_ceil(BACKDROP_MAX);
    if k <= 1 {
        return Ok((w, h, px));
    }
    shrink_bgra(w, h, &px, k).ok_or_else(|| "That picture is too narrow to use.".into())
}

/// The longest side a pointer picture may have: anything bigger isn't a pointer.
const POINTER_PICTURE_MAX: u32 = 4096;

/// Read a pointer picture (any format Windows can read) as BGRA, with its transparency.
fn load_pointer(path: &str) -> Result<(u32, u32, Vec<u8>), String> {
    let bytes = std::fs::read(path).map_err(|e| format!("Can't open the picture: {e}"))?;
    let (w, h, px) = vuoom_camera::jpeg::decode_bgra(&bytes)
        .map_err(|_| "That file isn't a picture Vuoom can read.".to_string())?;
    if w == 0 || h == 0 || w.max(h) > POINTER_PICTURE_MAX {
        return Err("That picture is too big for a pointer.".into());
    }
    Ok((w, h, px))
}

/// A pointer picture as the editor shows it.
#[derive(Debug, Clone, Serialize)]
pub struct PointerPicture {
    pub width: u32,
    pub height: u32,
    /// A small copy of it, as a PNG data URL.
    pub preview: String,
}

/// Read the pointer picture at `path` for the editor: its size and a small preview. A
/// file that isn't a picture is refused.
pub fn pointer_picture(path: &str) -> Result<PointerPicture, String> {
    let (width, height, px) = load_pointer(path)?;
    let img = RgbaImage::new(width, height, swizzle_rb(&px));
    let small = vuoom_encode::downscale_rgba(&img, 160);
    let png = encode_png_fast_to_vec(&small).map_err(|e| e.to_string())?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
    Ok(PointerPicture {
        width,
        height,
        preview: format!("data:image/png;base64,{b64}"),
    })
}

/// Shrink a `w`×`h` BGRA picture by the whole factor `k`, averaging each `k`×`k` block.
/// `None` when that leaves no pixels.
fn shrink_bgra(w: u32, h: u32, px: &[u8], k: u32) -> Option<(u32, u32, Vec<u8>)> {
    let (nw, nh) = (w / k, h / k);
    if nw == 0 || nh == 0 {
        return None;
    }
    let (k, w) = (k as usize, w as usize);
    let n = (k * k) as u32;
    let mut out = Vec::with_capacity(nw as usize * nh as usize * 4);
    for y in 0..nh as usize {
        for x in 0..nw as usize {
            let mut acc = [0u32; 4];
            for row in y * k..(y + 1) * k {
                let start = (row * w + x * k) * 4;
                for p in px[start..start + k * 4].as_chunks::<4>().0 {
                    for (a, &v) in acc.iter_mut().zip(p) {
                        *a += u32::from(v);
                    }
                }
            }
            out.extend(acc.map(|a| (a / n) as u8));
        }
    }
    Some((nw, nh, out))
}

/// Why captions aren't offered on this computer.
const CAPTIONS_CPU: &str = "Captions need a newer processor (most PCs from 2015 on).";
/// Why a clip can't be captioned.
const NO_SPEECH_TRACK: &str = "This take has no recorded sound to make captions from.";
/// Why captions made for one clip were not put on another.
const CAPTIONS_CLIP_CHANGED: &str =
    "Another clip was opened while the captions were being made. Make them again for this one.";

/// The track captions listen to: the microphone, or else the computer's sound (a take
/// that recorded a video or a call).
fn speech_track(project: &Project) -> Option<&AudioTrack> {
    let find = |kind: AudioKind| project.audio.iter().find(|t| t.kind == kind);
    find(AudioKind::Mic).or_else(|| find(AudioKind::System))
}

/// Recognized cues (track time) as project captions (source time), numbered from 1.
fn to_captions(cues: &[vuoom_captions::Cue], offset: f64) -> Vec<Caption> {
    cues.iter()
        .filter(|c| c.end + offset > 0.0)
        .zip(1..)
        .map(|(c, id)| Caption {
            id,
            text: c.text.clone(),
            range: TimeRange::new((c.start + offset).max(0.0), c.end + offset),
        })
        .collect()
}

/// Keep captions in time order (the timeline and the SRT file read them that way).
fn sort_captions(project: &mut Project) {
    let start = |c: &Caption| c.range.start;
    project
        .captions
        .sort_by(|a, b| start(a).total_cmp(&start(b)));
}

/// The project's captions on the output timeline (the exported video's clock). Captions
/// wholly trimmed or cut away are left out.
fn output_cues(project: &Project) -> Vec<vuoom_captions::Cue> {
    let (t0, span, regions, cuts) = out_mapping(project);
    let to_out = |t: f64| source_to_output(t - t0, span, &regions, &cuts);
    project
        .captions
        .iter()
        .filter(|c| !c.text.trim().is_empty())
        .map(|c| vuoom_captions::Cue {
            start: to_out(c.range.start),
            end: to_out(c.range.end),
            text: c.text.trim().to_string(),
        })
        .filter(|c| c.end - c.start >= 0.05)
        .collect()
}

fn caption_mut(project: &mut Project, id: u32) -> Result<&mut Caption, String> {
    project
        .captions
        .iter_mut()
        .find(|c| c.id == id)
        .ok_or_else(|| "no such caption".to_string())
}

/// The number the next step marker carries: one past the highest so far.
fn next_step(project: &Project) -> u32 {
    let steps = project.texts.iter().filter(|t| t.badge);
    let highest = steps
        .filter_map(|t| t.text.trim().parse::<u32>().ok())
        .max();
    highest.unwrap_or(0) + 1
}

fn next_id(project: &Project) -> u32 {
    let mut max = 0;
    for t in &project.texts {
        max = max.max(t.id);
    }
    for a in &project.arrows {
        max = max.max(a.id);
    }
    for h in &project.highlights {
        max = max.max(h.id);
    }
    for s in &project.strokes {
        max = max.max(s.id);
    }
    max + 1
}

/// Normalized points from the editor, clamped onto the frame.
fn clamp_points(points: &[[f64; 2]]) -> Vec<DVec2> {
    points
        .iter()
        .map(|&[x, y]| DVec2::new(x.clamp(0.0, 1.0), y.clamp(0.0, 1.0)))
        .collect()
}

fn default_end(t: f64, duration: f64) -> f64 {
    (t + 3.0).min(duration.max(t + 0.5))
}

// ── disk free-space guard ───────────────────────────────────────────────────────
// Frames stream straight to disk. The store compresses (XOR deltas + LZ4, see frame_store),
// usually by 20x or more, but a busy screen (video playback, fast scrolling) compresses far
// less, so the guard plans for a pessimistic ratio. Without it a full-screen/4K take could
// still fill a system disk, so `start_recording` checks free space up front and the drain re-checks while
// recording (see `frame_store::free_space_bytes`).

/// Default capture-rate cap for a recording (the UI can pick another, see `set_capture_fps`).
const DEFAULT_CAPTURE_FPS: u32 = 60;
type ExportSnapshot<'a> = (
    Arc<Project>,
    Arc<CameraTrack>,
    Arc<FrameStore>,
    i64,
    &'a Compositor,
    (u32, u32),
    BgFill,
);

/// Build the preview-only scene for `seek()`: SVG-owned annotations (`texts`, `arrows`,
/// `highlights`, `spot_corners`, `strokes`) are rendered live by `Stage.tsx`'s SVG overlay
/// and stripped here so the GPU never rasterizes them and editing them doesn't invalidate the
/// preview bitmap cache. Hide masks, mosaics, click ripples, keystroke chips, smooth cursor,
/// webcam bubble, captions, and motion blur stay because the GPU owns them.
fn build_preview_scene(
    project: &Project,
    track: &CameraTrack,
    out_w: u32,
    out_h: u32,
    t: f64,
) -> vuoom_render::Scene {
    let mut scene = build_scene(project, track, out_w, out_h, t);
    scene.texts.clear();
    scene.arrows.clear();
    scene.highlights.clear();
    scene.spot_corners.clear();
    scene.strokes.clear();
    scene
}

/// Visual-equivalence signature for the last published preview frame.
struct PreviewKey {
    clip_rev: u64,
    out_w: u32,
    out_h: u32,
    pixels_id: u64,
    cam_idx: Option<usize>,
    bg: BgFill,
    backdrop_path: Option<String>,
    pointer_path: Option<String>,
    scene: vuoom_render::Scene,
}

impl PreviewKey {
    #[allow(clippy::too_many_arguments)]
    fn matches(
        &self,
        clip_rev: u64,
        out_w: u32,
        out_h: u32,
        pixels_id: u64,
        cam_idx: Option<usize>,
        bg: BgFill,
        backdrop_path: Option<&str>,
        pointer_path: Option<&str>,
        scene: &vuoom_render::Scene,
    ) -> bool {
        self.clip_rev == clip_rev
            && self.out_w == out_w
            && self.out_h == out_h
            && self.pixels_id == pixels_id
            && self.cam_idx == cam_idx
            && self.bg == bg
            && self.backdrop_path.as_deref() == backdrop_path
            && self.pointer_path.as_deref() == pointer_path
            && self.scene.visually_equal(scene)
    }
}

/// Lock-free dedup signature for one composited output frame: if pixels, webcam frame, and
/// visually observable scene parameters match the previous frame, Stage 1 emits `ReadMsg::Repeat`
/// without decoding BGRA, hitting the GPU, or re-converting NV12/quantizing.
struct FrameKey {
    pixels_id: u64,
    cam_idx: Option<usize>,
    scene: vuoom_render::Scene,
}

impl FrameKey {
    fn matches(&self, pixels_id: u64, cam_idx: Option<usize>, scene: &vuoom_render::Scene) -> bool {
        self.pixels_id == pixels_id && self.cam_idx == cam_idx && self.scene.visually_equal(scene)
    }
}

struct ReadFrame {
    frame: crate::frame_store::StoredFrame,
    scene: vuoom_render::Scene,
    cam: Option<Arc<Decoded>>,
}

enum ReadMsg {
    Repeat,
    Frame(Box<ReadFrame>),
}

/// Stage 1 of the pipelined exporter: walk output frames `start..count`, skip exact visual
/// duplicates before disk/LZ4 decode, and stream decoded frames into the compositor channel.
#[allow(clippy::too_many_arguments)]
fn read_export_frames(
    start: usize,
    count: usize,
    initial_key: Option<FrameKey>,
    store: &FrameStore,
    project: &Project,
    track: &CameraTrack,
    cam_frames: Option<&crate::camera::Frames>,
    clock: Clock,
    start_qpc: i64,
    t0: f64,
    timeline: &TimelineMap,
    d_out: f64,
    out_w: u32,
    out_h: u32,
    fps: u32,
    cancel: &AtomicBool,
    tx: &std::sync::mpsc::SyncSender<Result<ReadMsg, String>>,
) {
    // Only reuse an initial key when resuming after frame 0 (e.g. GIF global palette sampled
    // frame 0 up front); start == 0 must always emit frame 0 in full so encoders have a base.
    let mut prev_key = if start > 0 { initial_key } else { None };
    for i in start..count {
        if cancel.load(Ordering::SeqCst) {
            let _ = tx.send(Err("export cancelled".into()));
            break;
        }
        let t_out = (i as f64 / f64::from(fps)).min(d_out);
        let t_src = t0 + timeline.output_to_source(t_out);
        let Some(idx) = nearest_idx_paced(store.recs(), clock, start_qpc, t_src, fps) else {
            let _ = tx.send(Err("no frames".into()));
            break;
        };
        let Some(pixels_id) = store.pixels_id_at(idx) else {
            let _ = tx.send(Err("no frames".into()));
            break;
        };
        let scene = build_scene_with_fps(project, track, out_w, out_h, t_src, f64::from(fps));
        let cam_idx = cam_frames.and_then(|cf| scene.camera.and_then(|b| cf.index_at(b.t)));
        if prev_key
            .as_ref()
            .is_some_and(|pk| pk.matches(pixels_id, cam_idx, &scene))
        {
            if tx.send(Ok(ReadMsg::Repeat)).is_err() {
                break;
            }
            continue;
        }
        let frame = match store.frame(idx) {
            Ok(f) => f,
            Err(e) => {
                let _ = tx.send(Err(e));
                break;
            }
        };
        let cam = cam_idx.and_then(|_| crate::camera::frame_for(&scene, cam_frames));
        prev_key = Some(FrameKey {
            pixels_id,
            cam_idx,
            scene: scene.clone(),
        });
        if tx
            .send(Ok(ReadMsg::Frame(Box::new(ReadFrame {
                frame,
                scene,
                cam,
            }))))
            .is_err()
        {
            break;
        }
    }
}

/// Frames an MP4 export reads ahead of the compositor, and composites ahead of the encoder.
/// Each is a full frame in memory, so these are kept short.
const READ_AHEAD: usize = 3;
const ENCODE_AHEAD: usize = 2;

/// Conservative capture rate (fps) used to size the write estimate. Real capture is
/// usually 30-60 fps; picking the low end keeps the estimate from over-reserving space.
const ESTIMATE_FPS: u64 = 30;
/// Pessimistic compression ratio for the estimate: typical screen content does far better,
/// busy full-motion content can do worse, and the drain's live floor check covers that tail.
const ESTIMATE_COMPRESSION: u64 = 4;
/// Absolute minimum free space to start any recording, regardless of dimensions, leaves
/// headroom so even a tiny capture can't creep a nearly-full disk to zero.
const MIN_FREE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Also require at least this many seconds of capture to fit, so a large/4K take that would
/// blow past the 2 GB floor in seconds is still blocked up front.
const MIN_FREE_SECONDS: u64 = 30;
/// Above the floor but below this many seconds of capture: start, but warn the user.
const LOW_FREE_SECONDS: u64 = 5 * 60;
/// How often (in frames) the drain re-checks free space, ~2 s at 30 fps, far from per-frame.
const DISK_CHECK_EVERY: u32 = 60;
/// The drain stops writing (salvaging the take) once free space drops below this, so a runaway
/// raw stream can't fully fill the volume before an actual write error would hit.
const DRAIN_STOP_FLOOR_BYTES: u64 = 512 * 1024 * 1024;

/// Bytes per second the store is planned to grow at for a `w`×`h` capture: raw BGRA
/// (`w*h*4` × a conservative fps) over a pessimistic compression ratio, ~62 MB/s at 1080p
/// and ~250 MB/s at 4K.
fn write_rate_bps(w: u32, h: u32) -> u64 {
    u64::from(w) * u64::from(h) * 4 * ESTIMATE_FPS / ESTIMATE_COMPRESSION
}

/// A dropped frame is only worth warning about once it's a material fraction of the take: more
/// than this share of all captured frames …
const DROP_WARN_FRACTION: f64 = 0.02;
/// … or more than this many frames outright. A handful of drops at capture start-up (before the
/// drain warms up) is normal and stays silent.
const DROP_WARN_MIN_FRAMES: u64 = 30;

/// Build the "capture couldn't keep up" warning if `dropped` is a material shortfall relative to
/// the `kept` frames written to disk. Percentage is measured against everything the capture
/// produced (`kept + dropped`). Returns `None` for a negligible number of drops.
fn dropped_frames_warning(dropped: u64, kept: usize) -> Option<String> {
    if dropped == 0 {
        return None;
    }
    let total = dropped + kept as u64;
    let pct = if total > 0 {
        dropped as f64 / total as f64 * 100.0
    } else {
        0.0
    };
    if dropped > DROP_WARN_MIN_FRAMES || pct > DROP_WARN_FRACTION * 100.0 {
        Some(format!(
            "Capture couldn't keep up, dropped {dropped} frames ({pct:.1}%). \
             Try 30 fps, a smaller region or a less busy disk."
        ))
    } else {
        None
    }
}

/// Decide whether a recording may start given `free_bytes` on the recording volume and the
/// capture dimensions. `Err` blocks the take (not enough space); `Ok(Some(_))` starts it but
/// carries a heads-up warning; `Ok(None)` is plenty of space.
fn check_free_space(free_bytes: u64, w: u32, h: u32) -> Result<Option<String>, String> {
    let rate = write_rate_bps(w, h).max(1);
    let floor = MIN_FREE_BYTES.max(rate.saturating_mul(MIN_FREE_SECONDS));
    let free_gb = free_bytes as f64 / 1e9;
    if free_bytes < floor {
        let need_gb = floor as f64 / 1e9;
        let mbps = rate / (1024 * 1024);
        return Err(format!(
            "Not enough disk space to record: only {free_gb:.1} GB free, need at least {need_gb:.1} GB. \
             A busy screen can write up to ~{mbps} MB/s at this size, free up space and try again."
        ));
    }
    if free_bytes < rate.saturating_mul(LOW_FREE_SECONDS) {
        let minutes = free_bytes / rate / 60;
        return Ok(Some(format!(
            "Heads up: your disk was low on space when recording started, about {minutes} min fits \
             ({free_gb:.1} GB free). Vuoom stops automatically before the disk fills."
        )));
    }
    Ok(None)
}

/// Grab a window via one ScreenCaptureKit frame (macOS), as a `data:image/png;base64,…` URL:
/// the very path the take itself records through, so the backdrop shows exactly what will
/// record.
#[cfg(target_os = "macos")]
pub fn screenshot_window(hwnd: isize) -> Result<String, String> {
    let (rx, handle) = spawn_capture(
        None,
        &CaptureSource::Window { hwnd },
        CaptureOptions {
            max_fps: 0,
            cursor: false,
        },
    );
    let frame = rx.recv_timeout(std::time::Duration::from_secs(3));
    handle.stop();
    let frame = frame.map_err(|e| format!("window screenshot failed: {e}"))?;
    let img = RgbaImage::new(frame.width, frame.height, swizzle_rb(&frame.bgra));
    let png = encode_png_fast_to_vec(&img).map_err(|e| e.to_string())?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
    Ok(format!("data:image/png;base64,{b64}"))
}

/// Grab a window's client area via `PrintWindow` (with the render-full-content flag so
/// GPU-composited apps like Chrome render), returning a `data:image/png;base64,…` URL.
/// Falls back to a display grab only if the caller decides; failures are loud here.
#[cfg(windows)]
pub fn screenshot_window(hwnd: isize) -> Result<String, String> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits,
        ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, HDC,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, PW_RENDERFULLCONTENT};

    let hwnd = HWND(hwnd as _);
    let mut rc = windows::Win32::Foundation::RECT::default();
    unsafe { GetClientRect(hwnd, &mut rc) }.map_err(|e| format!("GetClientRect failed: {e}"))?;
    let w = (rc.right - rc.left).max(1);
    let h = (rc.bottom - rc.top).max(1);

    unsafe {
        let hdc_window: HDC = GetDC(Some(hwnd));
        if hdc_window.is_invalid() {
            return Err("GetDC failed".into());
        }
        let hdc_mem: HDC = CreateCompatibleDC(Some(hdc_window));
        let bitmap = CreateCompatibleBitmap(hdc_window, w, h);
        let old = SelectObject(hdc_mem, bitmap.into());

        // PrintWindow with PW_CLIENTONLY | PW_RENDERFULLCONTENT: client area only, and
        // DirectComposition content (Chrome, Electron) actually renders.
        // windows-rs 0.62 files PrintWindow under Storage::Xps (metadata quirk).
        let drawn = windows::Win32::Storage::Xps::PrintWindow(
            hwnd,
            hdc_mem,
            windows::Win32::Storage::Xps::PRINT_WINDOW_FLAGS(
                PW_RENDERFULLCONTENT | windows::Win32::Storage::Xps::PW_CLIENTONLY.0,
            ),
        );
        let _ = drawn; // a partial grab still yields a usable backdrop

        let mut bi = BITMAPINFO::default();
        bi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        bi.bmiHeader.biWidth = w;
        // Negative height = top-down rows, the layout the rest of the pipeline expects.
        bi.bmiHeader.biHeight = -h;
        bi.bmiHeader.biPlanes = 1;
        bi.bmiHeader.biBitCount = 32;
        bi.bmiHeader.biCompression = DIB_RGB_COLORS.0;
        let mut pixels = vec![0u8; (w * h * 4) as usize];
        let lines = GetDIBits(
            hdc_mem,
            bitmap,
            0,
            h as u32,
            Some(pixels.as_mut_ptr().cast()),
            &mut bi,
            DIB_RGB_COLORS,
        );
        let _ = SelectObject(hdc_mem, old);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(hdc_mem);
        ReleaseDC(Some(hwnd), hdc_window);
        if lines == 0 {
            return Err("GetDIBits failed".into());
        }
        // The DIB is BGRA; the pipeline wants RGBA.
        let rgba = swizzle_rb(&pixels);
        let img = RgbaImage::new(w as u32, h as u32, rgba);
        let png = encode_png_fast_to_vec(&img).map_err(|e| e.to_string())?;
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
        Ok(format!("data:image/png;base64,{b64}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vuoom_input::RawEventKind;

    #[test]
    fn captions_are_timed_to_the_source_and_then_the_export() {
        let cue = |start: f64, end: f64, text: &str| vuoom_captions::Cue {
            start,
            end,
            text: text.into(),
        };
        // The track started 0.5 s before the recording's first frame.
        let heard = [
            cue(0.2, 0.4, "Gone"),
            cue(1.0, 2.0, "One"),
            cue(4.5, 6.0, "Two"),
        ];
        let caps = to_captions(&heard, -0.5);
        let starts: Vec<f64> = caps.iter().map(|c| c.range.start).collect();
        assert_eq!(starts, [0.5, 4.0]);
        assert_eq!(caps[0].id, 1);
        assert_eq!(caps[1].text, "Two");

        // Trimmed to [0.5, 8] with [1, 3] cut: "One" plays from 0, "Two" from 1.5.
        let mut p = Project::new(SourceInfo {
            path: String::new(),
            width: 100,
            height: 100,
            fps: 30.0,
            duration: 8.0,
        });
        p.captions = caps;
        p.captions.push(Caption {
            id: 3,
            text: "Cut away".into(),
            range: TimeRange::new(1.2, 2.8),
        });
        p.trim = Some(Trim {
            start: 0.5,
            end: 8.0,
        });
        p.cuts.push(Trim {
            start: 1.0,
            end: 3.0,
        });
        let cues = output_cues(&p);
        let texts: Vec<&str> = cues.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(texts, ["One", "Two"]);
        let times: Vec<(f64, f64)> = cues.iter().map(|c| (c.start, c.end)).collect();
        assert_eq!(times, [(0.0, 0.5), (1.5, 3.0)]);
    }

    #[test]
    fn pen_strokes_are_clamped_and_share_the_id_space() {
        let pts = clamp_points(&[[-0.5, 0.25], [0.5, 1.5]]);
        assert_eq!(pts, [DVec2::new(0.0, 0.25), DVec2::new(0.5, 1.0)]);
        let mut p = Project::new(SourceInfo {
            path: String::new(),
            width: 100,
            height: 100,
            fps: 30.0,
            duration: 4.0,
        });
        p.strokes.push(StrokeAnnotation {
            id: 7,
            points: pts,
            color: Color::WHITE,
            thickness: 0.006,
            range: TimeRange::new(0.0, 1.0),
        });
        assert_eq!(next_id(&p), 8);
    }

    #[test]
    fn backdrop_pictures_shrink_by_averaging() {
        // 4×2 BGRA: the left 2×2 block is all 10, the right one all 30.
        let px: Vec<u8> = (0..8)
            .flat_map(|i| {
                let v = if i % 4 < 2 { 10 } else { 30 };
                [v, v, v, 255]
            })
            .collect();
        let (w, h, out) = shrink_bgra(4, 2, &px, 2).unwrap();
        assert_eq!((w, h), (2, 1));
        assert_eq!(out, [10, 10, 10, 255, 30, 30, 30, 255]);
        assert!(shrink_bgra(3, 1, &px, 2).is_none());
    }

    #[test]
    fn a_new_take_gets_the_chosen_defaults() {
        let mut p = Project::new(SourceInfo {
            path: String::new(),
            width: 100,
            height: 100,
            fps: 30.0,
            duration: 4.0,
        });
        p.audio = vec![
            AudioTrack::new(AudioKind::Mic),
            AudioTrack::new(AudioKind::System),
        ];
        let d = TakeDefaults {
            clicks: true,
            keys: true,
            frame: "subtle".into(),
            denoise: true,
            auto_zoom: true,
            pointer: Some(CursorStyle {
                size: 99.0,
                opacity: 0.5,
                ..CursorStyle::default()
            }),
            click_style: Some(ClickStyle {
                effect: vuoom_project::ClickEffect::Pulse,
                size: 99.0,
                ..ClickStyle::default()
            }),
        };
        d.apply(&mut p);
        assert!(p.show_clicks && p.show_keys);
        // The click style last chosen in the editor carries over, kept in range.
        assert_eq!(p.click_style.effect, vuoom_project::ClickEffect::Pulse);
        let size = p.click_style.size;
        assert!((size - ClickStyle::MAX_SIZE).abs() < f32::EPSILON);
        // So does the pointer's look, for a take recorded with the smooth pointer.
        let look = d.pointer_style();
        assert!((look.size - CursorStyle::MAX_SIZE).abs() < f32::EPSILON);
        assert!((look.opacity - 0.5).abs() < f32::EPSILON);
        assert!(p.frame.padding > 0.0);
        // A frame over the default black backdrop gets the graphite gradient.
        assert_ne!(p.frame.background, Background::Solid(Color::BLACK));
        assert!(p.audio[0].denoise, "the microphone is cleaned");
        assert!(!p.audio[1].denoise, "system sound is left alone");
        // The engine's own default adds nothing.
        let mut plain = Project::new(p.source.clone());
        TakeDefaults::default().apply(&mut plain);
        assert!(!plain.show_clicks && plain.frame.padding <= 0.0);
        assert_eq!(plain.click_style, ClickStyle::default());
        let plain_look = TakeDefaults::default().pointer_style();
        assert_eq!(plain_look, CursorStyle::default());
        // Older front ends send neither.
        let old = r#"{"clicks":true,"keys":false,"frame":"none","denoise":false}"#;
        let old: TakeDefaults = serde_json::from_str(old).unwrap();
        assert!(old.pointer.is_none() && old.click_style.is_none());
    }

    fn rec(qpc: i64) -> FrameRec {
        FrameRec {
            qpc,
            w: 2,
            h: 2,
            offset: 0,
            len: 16,
            flags: 0,
        }
    }

    #[test]
    fn explicit_capture_rates_survive_sparse_frames_and_refresh_jitter() {
        let clock = Clock::new();
        let sparse = [rec(0), rec(clock.freq() * 2)];
        let fast_pair = [rec(0), rec(clock.freq() / 30)];
        assert_eq!(legacy_rate_estimate(60.0, &sparse, clock), None);
        assert_eq!(legacy_rate_estimate(24.0, &fast_pair, clock), None);
        assert_eq!(legacy_rate_estimate(2.0, &fast_pair, clock), Some(30.0));
    }

    #[test]
    fn the_recorded_rate_comes_from_the_gaps_not_the_count() {
        let clock = Clock::new();
        let frame = (clock.freq() as f64 / 60.0).round() as i64;
        // Three bursts of a 60 fps take with long still stretches between them: twenty
        // frames in a minute, which by count is a third of a frame a second.
        let mut recs = Vec::new();
        for burst in 0..3 {
            let start = i64::from(burst) * 20 * clock.freq();
            recs.extend((0..7).map(|k| rec(start + k * frame)));
        }
        assert_eq!(recorded_fps(&recs, clock), Some(60.0));
        // Nothing to go on.
        assert_eq!(recorded_fps(&[rec(1)], clock), None);
        assert_eq!(recorded_fps(&[], clock), None);
    }

    #[test]
    fn nearest_idx_picks_closest_frame_by_time() {
        let clock = Clock::new();
        let f = clock.freq();
        let start = 1000;
        // Frames captured 1s apart at t = 0, 1, 2, 3.
        let recs: Vec<FrameRec> = (0..4i64).map(|i| rec(start + i * f)).collect();

        assert_eq!(nearest_idx(&[], clock, start, 1.0), None);
        // Exact hits.
        assert_eq!(nearest_idx(&recs, clock, start, 0.0), Some(0));
        assert_eq!(nearest_idx(&recs, clock, start, 2.0), Some(2));
        // Out of range clamps to the ends.
        assert_eq!(nearest_idx(&recs, clock, start, -5.0), Some(0));
        assert_eq!(nearest_idx(&recs, clock, start, 99.0), Some(3));
        // Sample-and-hold: never shows a future frame early ahead of the pointer/ripple.
        assert_eq!(nearest_idx(&recs, clock, start, 1.4), Some(1));
        assert_eq!(nearest_idx(&recs, clock, start, 1.6), Some(1));
        assert_eq!(nearest_idx(&recs, clock, start, 1.999), Some(1));
    }

    // --- multi-monitor origin composition ---

    #[test]
    fn capture_region_offsets_crop_by_monitor_origin() {
        // A crop offset within a secondary monitor whose virtual-desktop origin is negative
        // (to the left of / above the primary).
        let r = CropRegion {
            x: 100,
            y: 50,
            w: 800,
            h: 600,
        };
        let region = compose_capture_region((-1920, -100), Some(r), 800, 600);
        assert_eq!(
            (region.x, region.y, region.w, region.h),
            (-1820, -50, 800, 600)
        );
    }

    #[test]
    fn a_region_that_hung_off_the_display_maps_onto_what_was_recorded() {
        // 2667 rows asked for, 1860 left on the display.
        let r = CropRegion {
            x: 750,
            y: 300,
            w: 1500,
            h: 2667,
        };
        let region = compose_capture_region((0, 0), Some(r), 1500, 1860);
        assert_eq!((region.w, region.h), (1500, 1860));
    }

    #[test]
    fn capture_region_without_crop_is_full_monitor_at_origin() {
        let full = compose_capture_region((-1920, -100), None, 1920, 1080);
        assert_eq!((full.x, full.y, full.w, full.h), (-1920, -100, 1920, 1080));
    }

    // --- poll-detected chord merge (dedup + normalized mapping) ---

    fn chord(qpc: i64, x: i32, y: i32) -> ChordMark {
        ChordMark { qpc, x, y }
    }

    #[test]
    fn poll_chord_marks_dedup_filter_and_map_negative_origin() {
        let clock = Clock::new();
        let f = clock.freq();
        let start = 0i64;
        let q = |t: f64| start + (t * f as f64) as i64;
        let duration = 10.0;
        // Secondary monitor to the LEFT of the primary: negative virtual-desktop origin.
        let region = CaptureRegion {
            x: -1920,
            y: 0,
            w: 1000,
            h: 500,
        };
        let hook_times = [2.0]; // a hook-detected zoom already sits at t = 2.0

        let marks = [
            chord(q(2.1), -1920 + 500, 250), // within 0.3s of the hook mark -> deduped away
            chord(q(5.0), -1920 + 500, 250), // region center -> (0.5, 0.5)
            chord(q(-1.0), 0, 0),            // before the epoch -> filtered
            chord(q(11.0), 0, 0),            // past the duration -> filtered
            chord(q(7.0), -1920 - 100, 999), // outside the region -> clamped to (0, 1)
        ];
        let out = merge_poll_chord_marks(&marks, &hook_times, &region, clock, start, duration);
        assert_eq!(out.len(), 2);
        match out[0] {
            InputEvent::ZoomMark { t, pos } => {
                assert!((t - 5.0).abs() < 1e-3);
                assert!((pos.x - 0.5).abs() < 1e-6 && (pos.y - 0.5).abs() < 1e-6);
            }
            _ => panic!("expected ZoomMark"),
        }
        match out[1] {
            // x left of the region -> negative ratio clamps to 0; y below the region -> clamps to 1.
            InputEvent::ZoomMark { pos, .. } => {
                assert!((pos.x - 0.0).abs() < 1e-9 && (pos.y - 1.0).abs() < 1e-9);
            }
            _ => panic!("expected ZoomMark"),
        }
    }

    #[test]
    fn poll_chord_mark_far_from_any_hook_mark_is_kept() {
        let clock = Clock::new();
        let f = clock.freq();
        let q = |t: f64| (t * f as f64) as i64;
        let region = CaptureRegion {
            x: 0,
            y: 0,
            w: 100,
            h: 100,
        };
        // Hook mark at 1.0; poll press 0.4s away (> 0.3s) is a distinct zoom, not a dup.
        let out = merge_poll_chord_marks(&[chord(q(1.4), 50, 50)], &[1.0], &region, clock, 0, 5.0);
        assert_eq!(out.len(), 1);
    }

    // --- pause -> cut conversion ---

    #[test]
    fn pauses_convert_to_sorted_clamped_cuts() {
        let clock = Clock::new();
        let f = clock.freq();
        let start = 5_000i64;
        let q = |t: f64| start + (t * f as f64) as i64;
        let duration = 10.0;
        let pauses = [
            (q(6.0), Some(q(7.0))),  // closed 6..7
            (q(2.0), Some(q(3.0))),  // closed 2..3 (earlier, must sort first among closed)
            (q(8.0), None),          // open at stop -> runs to the duration
            (q(4.0), Some(q(4.01))), // ~10ms span -> below the 0.05s floor, dropped
            (q(-1.0), Some(q(0.5))), // starts before the epoch -> start clamps to 0.0
        ];
        let cuts = pauses_to_cuts(&pauses, clock, start, duration);
        let got: Vec<(f64, f64)> = cuts.iter().map(|c| (c.start, c.end)).collect();

        assert_eq!(cuts.len(), 4); // the tiny span is dropped
        assert!(got.windows(2).all(|w| w[0].0 <= w[1].0)); // sorted by start
                                                           // Earliest span had a pre-epoch start clamped to 0.0.
        assert!((got[0].0 - 0.0).abs() < 1e-3 && (got[0].1 - 0.5).abs() < 1e-3);
        // The open span ends at the recording duration.
        let last = *got.last().unwrap();
        assert!((last.0 - 8.0).abs() < 1e-3 && (last.1 - 10.0).abs() < 1e-3);
    }

    #[test]
    fn pause_open_past_duration_clamps_to_duration() {
        let clock = Clock::new();
        let f = clock.freq();
        let q = |t: f64| (t * f as f64) as i64;
        // A closed span whose end overshoots the recording is clamped back to `duration`.
        let cuts = pauses_to_cuts(&[(q(1.0), Some(q(99.0)))], clock, 0, 4.0);
        assert_eq!(cuts.len(), 1);
        assert!((cuts[0].start - 1.0).abs() < 1e-3 && (cuts[0].end - 4.0).abs() < 1e-3);
    }

    #[test]
    fn zero_duration_pause_is_dropped() {
        let clock = Clock::new();
        // A pause and resume at the same instant produces no cut.
        assert!(pauses_to_cuts(&[(1_000, Some(1_000))], clock, 0, 5.0).is_empty());
    }

    // --- shortcut/special key tap extraction ---

    fn rawk(qpc: i64, kind: RawEventKind) -> RawEvent {
        RawEvent {
            qpc,
            x: 0,
            y: 0,
            kind,
        }
    }

    #[test]
    fn key_taps_label_chords_and_specials_but_not_plain_typing() {
        use vuoom_input::RawEventKind::{KeyDown, KeyUp};
        let clock = Clock::new();
        let f = clock.freq();
        let q = |t: f64| (t * f as f64) as i64;
        let duration = 10.0;

        let raw = [
            // Ctrl+Shift+P chord.
            rawk(q(1.0), KeyDown(0x11)),  // Ctrl
            rawk(q(1.01), KeyDown(0x10)), // Shift
            rawk(q(1.02), KeyDown(0x50)), // P
            rawk(q(1.03), KeyUp(0x50)),
            rawk(q(1.04), KeyUp(0x10)),
            rawk(q(1.05), KeyUp(0x11)),
            // Plain typing (no modifier, not a standalone special) -> never labeled.
            rawk(q(2.0), KeyDown(0x41)), // 'A'
            rawk(q(2.01), KeyUp(0x41)),
            // Standalone Enter -> labeled on its own.
            rawk(q(3.0), KeyDown(0x0D)),
            rawk(q(3.01), KeyUp(0x0D)),
            // Enter auto-repeat shortly after -> coalesced into the press above.
            rawk(q(3.2), KeyDown(0x0D)),
            // Past the recording end -> filtered.
            rawk(q(20.0), KeyDown(0x0D)),
        ];
        let taps = extract_key_taps(&raw, clock, 0, duration);
        let labels: Vec<&str> = taps.iter().map(|t| t.label.as_str()).collect();
        assert_eq!(labels, vec!["Ctrl+Shift+P", "Enter"]);
        assert!((taps[0].t - 1.02).abs() < 1e-3);
    }

    #[test]
    fn vuoom_control_chords_are_suppressed() {
        use vuoom_input::RawEventKind::{KeyDown, KeyUp};
        let clock = Clock::new();
        let f = clock.freq();
        let q = |t: f64| (t * f as f64) as i64;
        // The hotkeys' main modifier: Ctrl on Windows, Command on a Mac.
        let m: u16 = if cfg!(target_os = "macos") {
            0x5B
        } else {
            0x11
        };

        let raw = [
            // Ctrl+Shift+X, the stop hotkey, must not appear.
            rawk(q(1.0), KeyDown(m)),
            rawk(q(1.01), KeyDown(0x10)),
            rawk(q(1.02), KeyDown(0x58)), // X
            rawk(q(1.03), KeyUp(0x58)),
            rawk(q(1.04), KeyUp(0x10)),
            rawk(q(1.05), KeyUp(m)),
            // Ctrl+Shift+Z, the zoom chord, must not appear either.
            rawk(q(2.0), KeyDown(m)),
            rawk(q(2.01), KeyDown(0x10)),
            rawk(q(2.02), KeyDown(0x5A)), // Z
            rawk(q(2.03), KeyUp(0x5A)),
            rawk(q(2.04), KeyUp(0x10)),
            rawk(q(2.05), KeyUp(m)),
            // A real user chord (Ctrl+Shift+C) still renders.
            rawk(q(3.0), KeyDown(m)),
            rawk(q(3.01), KeyDown(0x10)),
            rawk(q(3.02), KeyDown(0x43)), // C
        ];
        let taps = extract_key_taps(&raw, clock, 0, 10.0);
        let labels: Vec<&str> = taps.iter().map(|t| t.label.as_str()).collect();
        let want = if cfg!(target_os = "macos") {
            "Cmd+Shift+C"
        } else {
            "Ctrl+Shift+C"
        };
        assert_eq!(labels, vec![want]);
    }

    // --- disk free-space guard ---

    const GB: u64 = 1_000_000_000;

    #[test]
    fn write_rate_scales_with_pixel_area() {
        // 4K has 4× the pixels of 1080p, so 4× the byte rate.
        assert_eq!(write_rate_bps(3840, 2160), 4 * write_rate_bps(1920, 1080));
        // 1080p at 30 fps over the pessimistic 4x ratio.
        assert_eq!(write_rate_bps(1920, 1080), 1920 * 1080 * 4 * 30 / 4);
    }

    #[test]
    fn free_space_blocks_below_absolute_floor() {
        // 1 GB is under the 2 GB hard floor even for a tiny capture.
        let err = check_free_space(GB, 640, 480).unwrap_err();
        assert!(err.contains("Not enough disk space"));
    }

    #[test]
    fn free_space_blocks_when_under_thirty_seconds_of_capture() {
        // 5 GB clears the 2 GB floor, but 4K is planned at ~250 MB/s, so 30 s needs ~7.5 GB.
        assert!(check_free_space(5 * GB, 3840, 2160).is_err());
    }

    #[test]
    fn free_space_warns_when_low_but_sufficient() {
        // 10 GB at 1080p: above the 2 GB floor but below the ~18.7 GB / 5 min warn line.
        let warn = check_free_space(10 * GB, 1920, 1080)
            .expect("should start")
            .expect("should warn");
        assert!(warn.contains("low on space"));
    }

    #[test]
    fn free_space_ok_when_plenty() {
        // 500 GB at 1080p clears even the 5 min warn line, no warning.
        assert_eq!(check_free_space(500 * GB, 1920, 1080), Ok(None));
    }

    // --- frame controls ---

    #[test]
    fn frame_info_reports_solid_and_gradient_backdrops() {
        let mut f = FrameStyle::default();
        assert_eq!(FrameInfo::of(&f).bg_kind, "solid");
        f.background = Background::preset("slate").unwrap();
        f.padding = 0.05;
        f.shadow.strength = 0.4;
        let info = FrameInfo::of(&f);
        assert_eq!(info.bg_kind, "gradient");
        assert!((info.padding - 0.05).abs() < 1e-9);
        assert!((info.shadow - 0.4).abs() < 1e-9);
    }

    #[test]
    fn pointer_shape_changes_are_kept_once_each() {
        use vuoom_input::{CursorKind, RawEventKind};
        let clock = Clock::new();
        let f = clock.freq();
        let at = |t: f64, kind: CursorKind| rawk((t * f as f64) as i64, RawEventKind::Cursor(kind));
        let raw = [
            at(0.1, CursorKind::Arrow), // what a take starts with: nothing to note
            at(1.0, CursorKind::Text),
            at(1.2, CursorKind::Text), // a repeat
            rawk((1.5 * f as f64) as i64, RawEventKind::KeyDown(0x41)),
            at(2.0, CursorKind::Other), // an app's own pointer: drawn as the arrow
            at(3.0, CursorKind::Hand),
            at(99.0, CursorKind::Move), // past the end: clamped onto it
        ];
        let shapes = extract_pointer_shapes(&raw, clock, 0, 10.0);
        let got: Vec<PointerShape> = shapes.iter().map(|s| s.shape).collect();
        let want = [
            PointerShape::Text,
            PointerShape::Arrow,
            PointerShape::Hand,
            PointerShape::Move,
        ];
        assert_eq!(got, want);
        assert!((shapes[0].t - 1.0).abs() < 1e-6);
        assert!((shapes[3].t - 10.0).abs() < 1e-9);
    }

    #[test]
    fn scaled_dims_shrink_but_never_grow() {
        // No cap, a cap at the size, a cap above it: unchanged.
        assert_eq!(scaled_dims(1920, 1080, None, false), (1920, 1080));
        assert_eq!(scaled_dims(1920, 1080, Some(1920), false), (1920, 1080));
        assert_eq!(scaled_dims(1920, 1080, Some(4000), false), (1920, 1080));
        assert_eq!(scaled_dims(1920, 1080, Some(0), false), (1920, 1080));
        // Scaled down, keeping the shape (the height rounds to nearest).
        assert_eq!(scaled_dims(1920, 1080, Some(1000), false), (1000, 563));
        assert_eq!(scaled_dims(1920, 1080, Some(1280), false), (1280, 720));
        // H.264 gets even sides.
        assert_eq!(scaled_dims(1920, 1080, Some(1000), true), (1000, 562));
        assert_eq!(scaled_dims(1920, 1080, Some(1001), true), (1000, 562));
        // A sliver stays at least a pixel (two for H.264) tall.
        assert_eq!(scaled_dims(4000, 4, Some(400), false), (400, 1));
        assert_eq!(scaled_dims(4000, 4, Some(400), true), (400, 2));
    }

    #[test]
    fn rgb01_clamps_components_and_is_opaque() {
        let c = rgb01([-1.0, 0.5, 2.0]);
        assert_eq!((c.r, c.g, c.b, c.a), (0.0, 0.5, 1.0, 1.0));
    }

    #[test]
    #[ignore = "1-minute realistic low-end screen export benchmark"]
    fn perf_1min_exports() {
        use std::io::Read;
        use std::time::Instant;

        const W: u32 = 1920;
        const H: u32 = 1080;
        const FPS: u32 = 30;
        const SECS: u32 = 60;
        const TOTAL_FRAMES: usize = (FPS * SECS) as usize; // 1,800 frames

        let dir = std::env::temp_dir().join(format!("vuoom-perf-1min-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store_dir = dir.join("store");
        std::fs::create_dir_all(&store_dir).unwrap();

        // Build a synthetic 1080p IDE/browser-like BGRA frame so colors, text-like contrast bars,
        // and subtle gradients match real desktop screen recordings.
        let mut bgra = vec![0u8; (W * H * 4) as usize];
        for y in 0..H {
            for x in 0..W {
                let i = ((y * W + x) * 4) as usize;
                let sidebar = x < 260;
                let topbar = y < 48;
                let card = (320..1840).contains(&x) && (96..980).contains(&y);
                let (b, g, r) = if topbar {
                    (46, 38, 34)
                } else if sidebar {
                    (38, 32, 29)
                } else if card && ((y / 24) % 2 == 0) && x < 1100 {
                    (58, 48, 42)
                } else {
                    (28 + (x / 64) as u8, 24 + (y / 48) as u8, 22)
                };
                bgra[i] = b;
                bgra[i + 1] = g;
                bgra[i + 2] = r;
                bgra[i + 3] = 255;
            }
        }

        let session = Session::new().expect("engine boots");
        let freq = session.clock.freq() as f64;
        let mut writer = FrameWriter::create(store_dir).expect("create store");
        let build_start = Instant::now();
        for f in 0..TOTAL_FRAMES {
            let phase = f % 90;
            let dirty = if f == 0 {
                None
            } else if phase < 27 {
                // Active typing/scrolling burst (~30% of frames): animate an area band.
                let top = 120 + ((phase as u32 * 28) % 600);
                let bottom = (top + 64).min(H);
                for y in top..bottom {
                    let row = (y * W * 4) as usize;
                    for x in 320..1200 {
                        let i = row + (x * 4) as usize;
                        bgra[i] = ((x + f as u32 * 7) % 255) as u8;
                        bgra[i + 1] = ((y + f as u32 * 3) % 220) as u8;
                        bgra[i + 2] = 190;
                    }
                }
                Some((top, bottom))
            } else if phase < 40 {
                // Cursor / small widget update (~14% of frames): small horizontal band.
                let y = 500 + (phase as u32 - 27) * 4;
                for dy in 0..8 {
                    let row = ((y + dy) * W * 4) as usize;
                    bgra[row + 400 * 4..row + 432 * 4].fill(220);
                }
                Some((y, (y + 8).min(H)))
            } else {
                // Idle pause / reading (~56% of frames): duplicate frame (`FLAG_DUP`).
                Some((0, 0))
            };
            writer
                .push(CapturedFrame {
                    width: W,
                    height: H,
                    bgra: bgra.clone(),
                    qpc: ((f as f64 / f64::from(FPS)) * freq).round() as i64,
                    dirty,
                })
                .expect("write frame");
        }
        let store = Arc::new(writer.finish().expect("finish store"));
        println!(
            "PERF 1min fixture: 1800 1080p frames built+encoded to FrameStore in {:.2}s",
            build_start.elapsed().as_secs_f64()
        );

        let mut project = Project::new(SourceInfo {
            path: String::new(),
            width: W,
            height: H,
            fps: f64::from(FPS),
            duration: f64::from(SECS),
        });
        project.frame = frame_for_preset("studio", &project.frame.background);
        let events = [
            vuoom_zoom::InputEvent::Click {
                t: 10.0,
                pos: DVec2::new(0.4, 0.45),
                button: vuoom_zoom::MouseButton::Left,
            },
            vuoom_zoom::InputEvent::Move {
                t: 12.0,
                pos: DVec2::new(0.6, 0.55),
            },
        ];
        project.zooms = plan_zooms(&events, f64::from(SECS), &ZoomConfig::default());
        let track = simulate(
            &events,
            &project.zooms,
            f64::from(SECS),
            f64::from(FPS),
            &ZoomConfig::default(),
        );

        {
            let mut e = session.edited.lock().unwrap();
            e.frames = Some(store);
            e.project = Some(Arc::new(project));
            e.track = Some(Arc::new(track));
            e.start_qpc = 0;
        }

        let check_header = |path: &Path, check: &dyn Fn(&[u8]) -> bool, name: &str| {
            let mut f = std::fs::File::open(path).expect("open export");
            let len = f.metadata().unwrap().len();
            assert!(len > 1024, "{name} output too small: {len} bytes");
            let mut head = [0u8; 32];
            let n = f.read(&mut head).unwrap();
            assert!(check(&head[..n]), "{name} invalid header: {:?}", &head[..n]);
            len
        };

        let bench = |name: &str,
                     filename: &str,
                     frames_approx: f64,
                     check: &dyn Fn(&[u8]) -> bool,
                     run: &dyn Fn(String) -> Result<(), String>| {
            let out = dir.join(filename);
            let at = Instant::now();
            run(out.to_string_lossy().into_owned())
                .unwrap_or_else(|e| panic!("{name} failed: {e}"));
            let secs = at.elapsed().as_secs_f64();
            let bytes = check_header(&out, check, name);
            println!(
                "PERF 1min {name}: {secs:.2}s ({:.1} fps, {:.2}x realtime), {:.1} KB",
                frames_approx / secs,
                60.0 / secs,
                bytes as f64 / 1024.0
            );
        };

        #[cfg(any(windows, target_os = "macos"))]
        bench(
            "mp4-1080p-30fps",
            "out.mp4",
            1800.0,
            &|h| h.windows(4).any(|w| w == b"ftyp"),
            &|p| session.export_mp4(p, 30, Some(1920), 80, false, &|_, _| {}),
        );
        bench(
            "webp-lossy-1080p-20fps",
            "out_lossy.webp",
            1200.0,
            &|h| h.len() >= 12 && &h[..4] == b"RIFF" && &h[8..12] == b"WEBP",
            &|p| session.export_webp(p, 20, Some(1920), 80, false, &|_, _| {}),
        );
        bench(
            "webp-lossless-1080p-20fps",
            "out_lossless.webp",
            1200.0,
            &|h| h.len() >= 12 && &h[..4] == b"RIFF" && &h[8..12] == b"WEBP",
            &|p| session.export_webp(p, 20, Some(1920), 80, true, &|_, _| {}),
        );
        bench(
            "gif-1280p-15fps",
            "out.gif",
            900.0,
            &|h| h.starts_with(b"GIF89a"),
            &|p| session.export_gif(p, 15, Some(1280), 80, true, &|_, _| {}),
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn preview_scene_strips_svg_annotations_and_keeps_gpu_overlays() {
        let mut project = Project::new(SourceInfo {
            path: String::new(),
            width: 1920,
            height: 1080,
            fps: 60.0,
            duration: 5.0,
        });
        let range = TimeRange::with_fade(0.0, 5.0, 0.0);
        project.texts.push(TextAnnotation {
            id: 1,
            text: "Hello".into(),
            pos: DVec2::new(0.2, 0.3),
            font_size: 0.05,
            color: Color::WHITE,
            bold: true,
            italic: false,
            background: true,
            font: String::new(),
            badge: false,
            range,
        });
        project.arrows.push(ArrowAnnotation {
            id: 2,
            from: DVec2::new(0.1, 0.1),
            to: DVec2::new(0.4, 0.4),
            color: Color::WHITE,
            thickness: 0.01,
            style: ArrowStyle::Arrow,
            curve: 0.0,
            range,
        });
        project.highlights.push(HighlightBox {
            id: 3,
            rect: Rect {
                x: 0.2,
                y: 0.2,
                w: 0.3,
                h: 0.3,
            },
            color: Color::WHITE,
            thickness: 0.01,
            filled: false,
            shape: HighlightShape::Rect,
            radius: 0.0,
            pixelate: false,
            range,
        });
        project.highlights.push(HighlightBox {
            id: 4,
            rect: Rect {
                x: 0.5,
                y: 0.5,
                w: 0.2,
                h: 0.2,
            },
            color: Color::BLACK,
            thickness: 0.0,
            filled: true,
            shape: HighlightShape::Mask,
            radius: 0.0,
            pixelate: false,
            range,
        });
        let track = simulate(&[], &[], 5.0, 60.0, &ZoomConfig::default());

        let scene_a = build_preview_scene(&project, &track, 1280, 720, 1.0);
        assert!(scene_a.texts.is_empty());
        assert!(scene_a.arrows.is_empty());
        assert!(scene_a.highlights.is_empty());
        assert!(scene_a.spot_corners.is_empty());
        assert!(scene_a.strokes.is_empty());
        assert_eq!(scene_a.masks.len(), 1, "hide masks remain GPU-rendered");

        let bg = background_fill(&project.frame);
        let key = PreviewKey {
            clip_rev: 1,
            out_w: 1280,
            out_h: 720,
            pixels_id: 42,
            cam_idx: None,
            bg,
            backdrop_path: None,
            pointer_path: None,
            scene: scene_a,
        };

        // Mutating an SVG-owned text annotation produces a visually equal preview scene.
        project.texts[0].text = "Updated".into();
        let scene_b = build_preview_scene(&project, &track, 1280, 720, 1.0);
        assert!(key.matches(1, 1280, 720, 42, None, bg, None, None, &scene_b));
        // Changing dimensions, frame pixels_id, or clip_rev invalidates the preview cache.
        assert!(!key.matches(1, 1920, 1080, 42, None, bg, None, None, &scene_b));
        assert!(!key.matches(1, 1280, 720, 43, None, bg, None, None, &scene_b));
        assert!(!key.matches(2, 1280, 720, 42, None, bg, None, None, &scene_b));
        // Moving a GPU-owned hide mask invalidates the preview cache.
        project.highlights[1].rect.x = 0.6;
        let scene_c = build_preview_scene(&project, &track, 1280, 720, 1.0);
        assert!(!key.matches(1, 1280, 720, 42, None, bg, None, None, &scene_c));
    }
}
