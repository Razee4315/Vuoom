//! Recording → project → preview/export orchestration, the engine glue.
//!
//! Ties the pieces together: capture + global input → auto-zoom plan + camera track →
//! composite → preview stream / GIF export. Frames stream to a disk-backed
//! [`FrameStore`] while recording, so clip length is bounded by disk, not RAM, and a
//! crashed session can be recovered on the next launch. See `docs/02-Architecture.md`.
//!
//! Runtime behaviour (capture/GPU/input) is verified by running on a real Windows machine;
//! CI verifies it compiles.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::audio::AudioChoice;
use crate::bundle;
use crate::camera::{CameraChoice, Decoded};
use crate::frame_store::{self, FrameRec, FrameStore, FrameWriter};
use crate::live_preview::{self, LivePreview};
use crate::window_track::WindowTrack;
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
    output_duration, ArrowAnnotation, ArrowStyle, AudioKind, AudioTrack, Background, CameraOverlay,
    Caption, CaptionStyle, ClickStyle, Color, CropRect, CursorStyle, FrameStyle, HighlightBox,
    HighlightShape, KeyTap, PointerLook, PointerShape, PointerShapeAt, Project, Rect, Shadow,
    SourceInfo, SpeedRegion, StrokeAnnotation, TextAnnotation, TimeRange, TimelineMap, Trim,
    ZoomConfig, ZoomKeyframe,
};
use vuoom_render::{
    build_scene_with_options, is_plain_1to1, mask_view, BgFill, Compositor, DragIndex, MaskView,
    RenderQuality, SceneOptions,
};
use vuoom_zoom::{
    plan_zooms, plan_zooms_from_clicks, simulate, CameraTrack, InputEvent, ZoomMode, ZoomStyle,
};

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
    pub crop: Option<CropRect>,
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
    /// The recording's own size in pixels, before any crop.
    pub source_width: u32,
    pub source_height: u32,
    /// How many edits can be undone and redone.
    pub undo_depth: usize,
    pub redo_depth: usize,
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

const PAUSE_FILE: &str = "pauses.log";
const RECORDING_DRIVE_ERROR: &str =
    "Vuoom couldn't write to the recording drive. Check that it has free space.";

type PauseSpans = Vec<(i64, Option<i64>)>;

struct PauseJournal {
    changes: std::sync::mpsc::Sender<(i64, std::sync::mpsc::Sender<bool>)>,
}

/// Note the recording clock's zero next to a take's frames: recovery needs it to line them up
/// with the sound and the edits.
fn note_epoch(dir: &Path, epoch: i64) -> std::io::Result<std::fs::File> {
    use std::io::Write;
    let mut file = std::fs::File::create_new(dir.join(PAUSE_FILE))?;
    writeln!(file, "{epoch}")?;
    Ok(file)
}

impl PauseJournal {
    fn start(dir: &Path, epoch: i64) -> Result<Self, String> {
        use std::io::Write;
        let mut file = note_epoch(dir, epoch).map_err(|_| RECORDING_DRIVE_ERROR)?;
        let (changes, rx) = std::sync::mpsc::channel::<(i64, std::sync::mpsc::Sender<bool>)>();
        std::thread::spawn(move || {
            for (tick, ack) in rx {
                let saved = writeln!(file, "{tick}")
                    .and_then(|()| file.sync_data())
                    .is_ok();
                let _ = ack.send(saved);
                if !saved {
                    break;
                }
            }
        });
        Ok(Self { changes })
    }

    fn record(&self, tick: i64) -> Result<(), String> {
        let (tx, rx) = std::sync::mpsc::channel();
        self.changes
            .send((tick, tx))
            .map_err(|_| RECORDING_DRIVE_ERROR)?;
        if !rx.recv().unwrap_or(false) {
            return Err(RECORDING_DRIVE_ERROR.into());
        }
        Ok(())
    }
}

/// The recording clock's zero and the pauses a take had, or `None` for one from before they
/// were kept (or whose first line never reached the disk).
fn read_pauses(dir: &Path) -> Option<(i64, PauseSpans)> {
    let text = std::fs::read_to_string(dir.join(PAUSE_FILE)).ok()?;
    // A last line without its end was cut off by the crash itself: nothing was recorded
    // after it, so there is nothing for it to hide.
    let whole = &text[..text.rfind('\n')?];
    let mut ticks = whole.lines().map_while(|l| l.parse::<i64>().ok());
    let epoch = ticks.next()?;
    let changes: Vec<_> = ticks.collect();
    let spans = changes
        .chunks(2)
        .map(|pair| (pair[0], pair.get(1).copied()))
        .collect();
    Some((epoch, spans))
}

pub struct CaptionJob {
    pub cancel: Arc<AtomicBool>,
    dir: PathBuf,
    track: AudioTrack,
    rev: u64,
}

impl CaptionJob {
    fn check(&self, edited: &Edited) -> Result<(), String> {
        if edited.clip_rev != self.rev || edited.dir.as_ref() != Some(&self.dir) {
            return Err(CAPTIONS_CLIP_CHANGED.into());
        }
        Ok(())
    }
}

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
    /// Follows the recorded window around the desktop (window recordings only).
    window_track: Option<WindowTrack>,
    /// The rotated recovery subdir this take streams into. The final manifest is written here
    /// at stop time (not the shared root), so each take is independently recoverable.
    recovery_dir: PathBuf,
    /// Pause spans `(start_qpc, end_qpc)`, an open span means "currently paused".
    /// Converted to cuts at stop time, so pauses stay editable in the timeline.
    pauses: Vec<(i64, Option<i64>)>,
    journal: PauseJournal,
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
    dir: Option<PathBuf>,
    /// `Arc` so an export can clone a handle under a short lock and then composite/encode
    /// (minutes of work) without holding the `edited` mutex, keeping scrub/edit/record
    /// responsive during export. The store reads frames from disk on demand.
    frames: Option<Arc<FrameStore>>,
    /// `Arc`-wrapped for O(1) zero-copy snapshots in `seek()` and `export_snapshot()`.
    project: Option<Arc<Project>>,
    track: Option<Arc<CameraTrack>>,
    /// Built outside the edit lock on the first preview with a redrawn cursor. Edits and
    /// undo keep the input log. Loading or joining a clip creates a fresh `Edited`.
    preview_drags: Arc<OnceLock<DragIndex>>,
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
    undo: Vec<(String, Project)>,
    redo: Vec<Project>,
    /// When the newest undo step was last added to, or `None` after an undo or a redo. An
    /// edit only joins it while the run it belongs to is still going (see [`MERGE_WITHIN`]).
    last_edit: Option<Instant>,
    /// Counts every change to the project, and what it stood at when it was last saved.
    edits: u64,
    saved_edits: u64,
    /// The clip has a project folder of its own, so edits not saved there are kept for
    /// recovery. A sample just opened has none worth keeping, and a take is kept anyway.
    opened: bool,
}

impl Edited {
    fn edit<T>(
        &mut self,
        tag: &str,
        f: impl FnOnce(&mut Project) -> Result<T, String>,
    ) -> Result<T, String> {
        let current = Arc::make_mut(self.project.as_mut().ok_or("no recording")?);
        let mut next = clone_edits(current);
        let result = f(&mut next)?;
        // Setting what is already set is no edit: it would be an undo step that does nothing
        // visible, and take Redo away.
        if without_logs(current, |now| *now == next) {
            return Ok(result);
        }
        let before = swap_edits(current, next);
        remember(self, tag, before);
        Ok(result)
    }

    fn restore_edits(&mut self, next: Project) -> Result<Project, String> {
        let current = Arc::make_mut(self.project.as_mut().ok_or("no recording")?);
        let changed = current.zooms != next.zooms
            || current.zoom_config != next.zoom_config
            || current.crop != next.crop
            || current.source.duration != next.source.duration
            || current.source.fps != next.source.fps;
        let previous = swap_edits(current, next);
        self.edits += 1;
        if changed {
            resimulate(self);
        }
        Ok(previous)
    }

    fn backing(&self) -> Result<(Arc<Project>, PathBuf), String> {
        Ok((
            self.project.clone().ok_or("no recording")?,
            self.dir.clone().ok_or("no recording")?,
        ))
    }

    fn protected_dir(&self, add: bool) -> Option<&Path> {
        self.dir.as_deref().filter(|_| add)
    }
}

/// Undo only stores edits. The three immutable logs stay with the live project,
/// including when undo and redo exchange it with an older version.
fn clone_edits(project: &mut Project) -> Project {
    without_logs(project, |p| p.clone())
}

/// Look at a project with its three logs set aside (they can be megabytes).
fn without_logs<T>(project: &mut Project, look: impl FnOnce(&Project) -> T) -> T {
    let events = std::mem::take(&mut project.events);
    let shapes = std::mem::take(&mut project.pointer_shapes);
    let keys = std::mem::take(&mut project.key_taps);
    let seen = look(project);
    project.events = events;
    project.pointer_shapes = shapes;
    project.key_taps = keys;
    seen
}

fn swap_edits(current: &mut Project, mut next: Project) -> Project {
    std::mem::swap(&mut current.events, &mut next.events);
    std::mem::swap(&mut current.pointer_shapes, &mut next.pointer_shapes);
    std::mem::swap(&mut current.key_taps, &mut next.key_taps);
    std::mem::replace(current, next)
}

/// Undo history depth.
const UNDO_CAP: usize = 100;

/// Edits of the same kind are one undo step while they follow each other this closely: typing,
/// a slider being dragged. After a pause the next one is something the user did anew.
const MERGE_WITHIN: Duration = Duration::from_millis(1200);

/// Whether an edit tagged `tag` belongs to the newest undo step.
fn joins_last(edited: &Edited, tag: &str) -> bool {
    !tag.is_empty()
        && edited.undo.last().is_some_and(|(t, _)| t == tag)
        && edited
            .last_edit
            .is_some_and(|at| at.elapsed() < MERGE_WITHIN)
}

/// Record the current project state before a mutation. Snapshots following each other closely
/// with the same non-empty `tag` coalesce: only the first keeps its pre-state, so a typing run
/// or a slider drag undoes as a single step. Any snapshot clears the redo branch.
fn snapshot(edited: &mut Edited, tag: &str) {
    if joins_last(edited, tag) {
        edited.redo.clear();
        edited.last_edit = Some(Instant::now());
        edited.edits += 1;
        return;
    }
    let Some(p) = edited.project.as_mut() else {
        return;
    };
    let before = clone_edits(Arc::make_mut(p));
    remember(edited, tag, before);
}

fn remember(edited: &mut Edited, tag: &str, before: Project) {
    edited.redo.clear();
    edited.edits += 1;
    let joins = joins_last(edited, tag);
    edited.last_edit = Some(Instant::now());
    if joins {
        return;
    }
    edited.undo.push((tag.to_string(), before));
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

impl FrameIndex {
    fn matches(&self, image: &RgbaImage) -> bool {
        self.w != 0
            && self.h != 0
            && (self.w, self.h) == (image.width, image.height)
            && (self.w as usize)
                .checked_mul(self.h as usize)
                .and_then(|n| n.checked_mul(4))
                == Some(image.pixels.len())
    }
}

/// Keep a damaged duration or frame rate from sizing an unbounded camera track.
/// Ten million poses allow over 46 hours at the simulator's 60 Hz minimum.
fn validate_source(source: &SourceInfo) -> Result<(), String> {
    let poses = (source.duration * source.fps.max(60.0)).ceil();
    if source.duration < 0.0
        || source.width == 0
        || source.height == 0
        || source.width > 65_536
        || source.height > 65_536
        || !(0.0..=1000.0).contains(&source.fps)
        || !(0.0..10_000_000.0).contains(&poses)
    {
        return Err("This project has a frame size, length or frame rate Vuoom can't use.".into());
    }
    Ok(())
}

/// The compositor and the picture files it was last given.
struct Gpu {
    compositor: Compositor,
    backdrop: Mutex<Option<String>>,
    pointer: Mutex<Option<String>>,
}

impl Gpu {
    fn open() -> Option<Arc<Self>> {
        Some(Arc::new(Self {
            compositor: Compositor::new()?,
            backdrop: Mutex::new(None),
            pointer: Mutex::new(None),
        }))
    }

    /// Keep the pictures in step with the project: load one when it changes, drop it when it
    /// is no longer used. A picture that can't be read any more (moved, deleted) leaves a
    /// black backdrop or Vuoom's own pointer, and the log says why.
    fn sync(&self, project: &Project) {
        let backdrop = match &project.frame.background {
            Background::Image { path } => Some(path.as_str()),
            _ => None,
        };
        let pointer = project.cursor.as_ref().and_then(CursorStyle::image_path);
        sync_picture(&self.backdrop, backdrop, load_backdrop, |picture| {
            self.compositor.set_backdrop_image(picture);
        });
        sync_picture(&self.pointer, pointer, load_pointer, |picture| {
            self.compositor.set_pointer_image(picture);
        });
    }
}

type Picture = (u32, u32, Vec<u8>);

fn sync_picture(
    held: &Mutex<Option<String>>,
    want: Option<&str>,
    load: impl FnOnce(&str) -> Result<Picture, String>,
    give: impl FnOnce(Option<(&[u8], u32, u32)>),
) {
    let mut held = held.lock().unwrap_or_else(|e| e.into_inner());
    if held.as_deref() == want {
        return;
    }
    let picture = want.map(load).transpose().unwrap_or_else(|e| {
        tracing::warn!("picture: {e}");
        None
    });
    give(picture.as_ref().map(|(w, h, px)| (px.as_slice(), *w, *h)));
    *held = want.map(str::to_owned);
}

/// The pixels of a composited frame, or why there are none.
fn drawn(compositor: &Compositor, rgba: Vec<u8>) -> Result<Vec<u8>, String> {
    if rgba.is_empty() {
        return Err(compositor.take_failure());
    }
    Ok(rgba)
}

/// The app's recording/editing/export engine, held as Tauri managed state.
pub struct Session {
    preview: PreviewServer,
    /// What previews and exports are drawn on; `None` when this computer has no usable GPU.
    gpu: Mutex<Option<Arc<Gpu>>>,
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
    mic_request: AtomicU64,
    camera_request: AtomicU64,
    /// The webcam for the next recording, and the one kept open for the live bubble.
    camera_choice: Mutex<CameraChoice>,
    /// How the next take starts out (see [`TakeDefaults`]).
    take_defaults: Mutex<TakeDefaults>,
    camera: crate::camera::Camera,
    /// Serialize storage replacement with jobs that still need the files by name.
    storage: Mutex<Option<bundle::SavedMedia>>,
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

pub(crate) fn unique_id() -> u128 {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    now ^ (u128::from(std::process::id()) << 64)
        ^ u128::from(SEQUENCE.fetch_add(1, Ordering::Relaxed))
}

/// Enough of [`unique_id`] to name a file beside a user's: short, so a long name still fits.
pub(crate) fn short_id() -> u64 {
    let id = unique_id();
    (id ^ (id >> 64).wrapping_mul(0x9e37_79b9)) as u64 & 0xffff_ffff_ffff
}

/// The file an export is written to: a hidden name of its own beside the one the user chose,
/// with the same extension (it names the format). Removed when dropped unfinished.
struct ExportPart(PathBuf);

/// Unfinished export files right now.
static EXPORTS: AtomicU32 = AtomicU32::new(0);

/// Wait until every export has finished or cleaned up after itself, at most `limit`.
pub fn wait_for_exports(limit: Duration) {
    let until = std::time::Instant::now() + limit;
    while EXPORTS.load(Ordering::SeqCst) > 0 && std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
}

impl ExportPart {
    fn reserve(out: &Path) -> Result<Self, String> {
        let ext = out
            .extension()
            .map(|s| format!(".{}", s.to_string_lossy()))
            .unwrap_or_default();
        remove_stale_parts(out);
        loop {
            // Without the video's own name: a long title would make the path too long.
            let path = out.with_file_name(format!("{PART_NAME}{:x}{ext}", short_id()));
            match std::fs::File::create_new(&path) {
                Ok(_) => {
                    EXPORTS.fetch_add(1, Ordering::SeqCst);
                    return Ok(Self(path));
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => {
                    return Err("Vuoom can't write to that folder. Choose another one.".into())
                }
            }
        }
    }

    /// Put the finished export in its place and return where it is. When `out` can't be
    /// replaced (an earlier export that is open in a player), minutes of work are not thrown
    /// away: it goes beside it, under a name that is free.
    fn finish(mut self, out: &Path, cancel: &AtomicBool) -> Result<PathBuf, String> {
        if cancel.load(Ordering::SeqCst) {
            return Err("export cancelled".into());
        }
        let kept = std::fs::rename(&self.0, out)
            .map(|()| out.to_path_buf())
            .or_else(|e| {
                tracing::warn!("couldn't replace {}: {e}", out.display());
                let beside = free_name(out).ok_or(e)?;
                std::fs::rename(&self.0, &beside).map(|()| beside)
            })
            .map_err(|e| format!("could not write {}: {e}", out.display()))?;
        self.0.clear();
        Ok(kept)
    }
}

/// How the error starts when the graphics card's encoder gave up part way. Those work in the
/// background, so a session that can't be used may only say so many frames in, or at the end:
/// the export then runs once more without it, instead of failing the same way every time.
const HARDWARE_FAILED: &str = "hardware encoder: ";

/// Mark an encoder error that the software encoder may not run into: not a cancelled export,
/// and not a full disk.
fn blame_hardware(hardware: bool, e: String) -> String {
    let anyones = e.contains("export cancelled") || e.contains("0x80070070");
    if hardware && !anyones {
        format!("{HARDWARE_FAILED}{e}")
    } else {
        e
    }
}

/// How the name of an unfinished export starts, before its id and its ending.
const PART_NAME: &str = ".vuoom-export-";

/// `name (2).ext` beside `out`, or the next number that isn't taken.
fn free_name(out: &Path) -> Option<PathBuf> {
    let stem = out.file_stem()?.to_string_lossy();
    let ext = out
        .extension()
        .map(|s| format!(".{}", s.to_string_lossy()))
        .unwrap_or_default();
    (2..1000)
        .map(|n| out.with_file_name(format!("{stem} ({n}){ext}")))
        .find(|path| !path.exists())
}

/// Remove unfinished exports that a crash left beside `out`, if they are more than a day old
/// (a younger one may be another Vuoom still at work).
fn remove_stale_parts(out: &Path) {
    let Some(entries) = out.parent().and_then(|dir| std::fs::read_dir(dir).ok()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let id = name.to_string_lossy();
        let Some(id) = id
            .strip_prefix(PART_NAME)
            .and_then(|rest| rest.split('.').next())
        else {
            continue;
        };
        let ours = !id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit());
        let old = entry
            .metadata()
            .ok()
            .filter(std::fs::Metadata::is_file)
            .and_then(|m| m.modified().ok()?.elapsed().ok())
            .is_some_and(|age| age > Duration::from_secs(24 * 60 * 60));
        if ours && old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

impl Drop for ExportPart {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.0);
        }
        EXPORTS.fetch_sub(1, Ordering::SeqCst);
    }
}

fn current_request(generation: &AtomicU64, request: u64) -> bool {
    generation.load(Ordering::SeqCst) == request
}

fn check_capture(
    backend: vuoom_capture::Backend,
    error: impl FnOnce() -> Option<String>,
) -> Result<(), String> {
    if backend == vuoom_capture::Backend::Unavailable {
        return Err(error().unwrap_or_else(|| {
            "That can't be recorded right now. Choose something else to record.".into()
        }));
    }
    Ok(())
}

fn notify_trouble(notice: &mut Option<impl FnOnce(&str)>) {
    if let Some(send) = notice.take() {
        send("The picture is no longer being recorded. Stop the recording, then check your disk space and what you chose to record.");
    }
}

fn combine_warnings(a: Option<String>, b: Option<String>) -> Option<String> {
    match (a, b) {
        (Some(a), Some(b)) => Some(format!("{a}\n{b}")),
        (a, b) => a.or(b),
    }
}

fn is_placeholder(project: &Project) -> bool {
    project.source.duration <= 0.0 || project.source.width == 0
}

fn read_recovery(dir: PathBuf) -> Option<(PathBuf, Project, FrameStore)> {
    let json = std::fs::read_to_string(frame_store::project_path(&dir)).ok()?;
    let project = Project::from_json(&json).ok()?;
    if !is_placeholder(&project) {
        validate_source(&project.source).ok()?;
    }
    let store = FrameStore::open(&dir).ok()?;
    (!store.is_empty()).then_some((dir, project, store))
}

fn recoverable(active: Option<&Path>) -> Option<(PathBuf, Project, FrameStore)> {
    let latest = frame_store::latest_recoverable(active)?;
    recovery_from(&frame_store::recovery_root(), latest, active)
}

fn recovery_from(
    root: &Path,
    latest: PathBuf,
    active: Option<&Path>,
) -> Option<(PathBuf, Project, FrameStore)> {
    if let Some(clip) = read_recovery(latest.clone()) {
        return Some(clip);
    }
    // A torn manifest from an older version mustn't hide the previous take.
    let mut older: Vec<_> = std::fs::read_dir(root)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let dir = entry.path();
            let id = entry.file_name().to_str()?.parse::<u128>().ok()?;
            (dir != latest && active != Some(dir.as_path())).then_some((id, dir))
        })
        .collect();
    older.sort_unstable_by_key(|(id, _)| std::cmp::Reverse(*id));
    older.into_iter().find_map(|(_, dir)| read_recovery(dir))
}

const JOIN_FAILED: &str =
    "The take couldn't be added. File > Recover last session opens it on its own.";
const JOIN_INCOMPLETE: &str =
    "The take was only partly added. File > Recover last session opens it on its own.";

fn temporary_store(dir: &Path) -> bool {
    frame_store::is_scratch(dir) || dir == frame_store::sample_dir()
}

fn save_manifest(dir: &Path, project: &Project) -> Result<(), String> {
    let json = project.to_json().map_err(|e| e.to_string())?;
    frame_store::write_manifest(dir, &json).map_err(|e| format!("autosave: {e}"))
}

fn finish_join(dir: &Path, take: &Path, saved: Result<(), String>, camera: bool) -> Option<String> {
    // The base now has new frames even if the audio or manifest failed.
    frame_store::clear_kept(dir);
    if let Err(e) = saved {
        tracing::error!("finishing added take failed: {e}");
        return Some(JOIN_INCOMPLETE.into());
    }
    let _ = std::fs::remove_dir_all(take);
    camera.then(|| "The added take's camera isn't shown: a clip has one camera track.".to_string())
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
        frame_store::clear_leftovers();
        frame_store::settle_scratch();
        // The GPU compositor backs both preview and export. If it can't be created (no adapter,
        // driver failure) every seek/export downstream returns "no GPU compositor", log it
        // once here at the source instead of leaving those failures unexplained.
        let gpu = Gpu::open();
        if gpu.is_none() {
            tracing::error!("no GPU compositor available, preview and export will not work");
        }
        Ok(Self {
            preview,
            gpu: Mutex::new(gpu),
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
            mic_request: AtomicU64::new(0),
            camera_request: AtomicU64::new(0),
            camera_choice: Mutex::new(CameraChoice::default()),
            take_defaults: Mutex::new(TakeDefaults::default()),
            camera: crate::camera::Camera::default(),
            storage: Mutex::new(None),
            export_cancel: AtomicBool::new(false),
            estimate_gen: AtomicU64::new(0),
            clip_rev: AtomicU64::new(0),
            preview_gen: AtomicU64::new(0),
            seek_gen: AtomicU64::new(0),
            last_preview: Mutex::new(None),
            captions_cancel: Arc::new(AtomicBool::new(false)),
        })
    }

    fn require_idle(&self) -> Result<(), String> {
        if self
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
        {
            return Err("Stop the recording before opening another clip.".into());
        }
        Ok(())
    }

    fn current_dir(&self) -> Option<PathBuf> {
        self.edited
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .dir
            .clone()
    }

    fn next_clip_rev(&self) -> u64 {
        self.clip_rev.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Clear the preview visual-dedup cache so the next `seek()` always composites and sends a
    /// fresh frame (called on clip changes, record-flow transitions, and WS reconnects).
    /// The GPU, opened again if it was lost (a driver update or crash, an unplugged external
    /// card) since the last frame.
    fn gpu(&self) -> Result<Arc<Gpu>, String> {
        let mut slot = self.gpu.lock().unwrap_or_else(|e| e.into_inner());
        let held = slot.as_ref().ok_or("no GPU compositor")?;
        if !held.compositor.is_lost() {
            return Ok(Arc::clone(held));
        }
        tracing::warn!("the graphics device was lost, opening it again");
        let fresh = Gpu::open().ok_or_else(|| held.compositor.take_failure())?;
        tracing::info!("now drawing on {}", fresh.compositor.adapter());
        *slot = Some(Arc::clone(&fresh));
        self.redraw_next();
        Ok(fresh)
    }

    /// Forget the frame a newly connected preview is sent first, so one recording never shows
    /// up in place of another.
    fn clear_preview(&self) {
        self.preview.sink().clear();
        self.invalidate_preview();
    }

    pub fn invalidate_preview(&self) {
        self.seek_gen.fetch_add(1, Ordering::Relaxed);
        self.redraw_next();
    }

    /// Draw the next frame even if nothing in the project changed since the last one.
    fn redraw_next(&self) {
        self.preview_gen.fetch_add(1, Ordering::SeqCst);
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
        dir: PathBuf,
    ) {
        let cached_fps = legacy_rate_estimate(project.source.fps, store.recs(), self.clock);
        let clip_rev = self.next_clip_rev();
        self.cancel_estimate();
        {
            let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
            // The clip that goes was saved, or the user let go of its edits.
            if let Some(old) = edited.dir.as_ref().filter(|old| **old != dir) {
                frame_store::clear_edited(old);
            }
            // Fresh clip → fresh (empty) undo history.
            *edited = Edited {
                dir: Some(dir),
                frames: Some(Arc::new(store)),
                project: Some(Arc::new(project)),
                track: Some(Arc::new(track)),
                start_qpc,
                cached_fps,
                clip_rev,
                ..Edited::default()
            };
        }
        self.clear_preview();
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
        if let Some(path) = style.as_ref().and_then(CursorStyle::image_path) {
            if !self.uses_pointer(path) {
                load_pointer(path)?;
                self.reload_picture(|gpu| &gpu.pointer);
            }
        }
        self.with_project("cursor-style", |p| {
            p.cursor = style;
            Ok(())
        })
    }

    /// Whether the clip's pointer already is the picture at `path`.
    fn uses_pointer(&self, path: &str) -> bool {
        let edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        let cursor = edited.project.as_ref().and_then(|p| p.cursor.as_ref());
        cursor.and_then(CursorStyle::image_path) == Some(path)
    }

    /// Read a picture again for the next frame, even from the same path: the file behind it
    /// may have changed since.
    fn reload_picture(&self, which: impl FnOnce(&Gpu) -> &Mutex<Option<String>>) {
        if let Ok(gpu) = self.gpu() {
            *which(&gpu).lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
        self.redraw_next();
    }

    /// Read the pointer picture at `path` for the editor, and have the next frame use it as
    /// it is now.
    pub fn pointer_picture(&self, path: &str) -> Result<PointerPicture, String> {
        let picture = pointer_picture(path)?;
        self.reload_picture(|gpu| &gpu.pointer);
        Ok(picture)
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

    pub fn request_mic(&self) -> u64 {
        self.mic_request.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn request_camera(&self) -> u64 {
        self.camera_request.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn invalidate_devices(&self) {
        self.request_mic();
        self.request_camera();
    }

    /// Start (or stop) a microphone check: a live level for the recording UI's meter,
    /// nothing is saved. Ignored while recording (the take's own capture feeds the meter).
    pub fn set_mic_check(
        &self,
        request: u64,
        on: bool,
        device: Option<String>,
    ) -> Result<(), String> {
        // Read the recording flag on its own: `start_recording` takes `active` and then
        // `mic_check`, so holding `mic_check` while locking `active` could deadlock.
        let recording = self
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        // Open the device before taking the lock: it can take a moment, and the level
        // meter polls through the same lock.
        if !current_request(&self.mic_request, request) {
            return Ok(());
        }
        let next = if on && !recording {
            let anchor = Anchor {
                start_qpc: self.clock.now(),
                freq: self.clock.freq(),
            };
            Some(Recorder::start(AudioSource::Mic(device), None, anchor)?)
        } else {
            None
        };
        let previous = {
            let active = self.active.lock().unwrap_or_else(|e| e.into_inner());
            let mut check = self.mic_check.lock().unwrap_or_else(|e| e.into_inner());
            if active.is_some() || !current_request(&self.mic_request, request) {
                return Ok(());
            }
            std::mem::replace(&mut *check, next)
        };
        drop(previous);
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
        // Only to look up where the clip is, and not while its sound is cleaned up: that takes
        // seconds for a long take, and a recording started right after it would begin that
        // much later than its countdown said. If the clip goes away meanwhile, nobody is
        // waiting for the answer any more, and it isn't written where another clip is by then.
        let storage = self.storage.lock().unwrap_or_else(|e| e.into_inner());
        let (project, dir) = self
            .edited
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .backing()?;
        drop(storage);
        let track = project
            .audio
            .iter()
            .find(|t| t.kind == kind)
            .cloned()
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
            // The window draws itself for this, so one that has stopped responding never
            // answers. The picker works without the picture. One question at a time: each holds
            // a picture the size of the window until it is answered.
            static ASKING: AtomicBool = AtomicBool::new(false);
            const SILENT: &str = "the window isn't responding";
            if ASKING.swap(true, Ordering::SeqCst) {
                return Err(SILENT.into());
            }
            let (tx, rx) = sync_channel(1);
            std::thread::spawn(move || {
                let shot = screenshot_window(w.hwnd);
                ASKING.store(false, Ordering::SeqCst);
                let _ = tx.send(shot);
            });
            return rx
                .recv_timeout(Duration::from_millis(1500))
                .map_err(|_| SILENT.to_string())?;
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
        let gpu = self.gpu.lock().unwrap_or_else(|e| e.into_inner());
        gpu.is_some()
    }

    /// The GPU preview and export run on, for diagnostics.
    pub fn gpu_summary(&self) -> String {
        match &*self.gpu.lock().unwrap_or_else(|e| e.into_inner()) {
            Some(gpu) => gpu.compositor.adapter().to_string(),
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
    #[cfg(all(test, target_os = "macos"))]
    pub fn start_recording(&self) -> Result<(), String> {
        self.start_with_notice(|_| {})
    }

    pub fn start_with_notice(
        &self,
        trouble: impl FnOnce(&str) + Send + 'static,
    ) -> Result<(), String> {
        let _storage = self.storage.lock().unwrap_or_else(|e| e.into_inner());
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
        let (base_dir, base_pointer) = {
            let edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
            let dir = edited.protected_dir(self.append_next.load(Ordering::Relaxed));
            let project = edited.project.as_ref().filter(|_| dir.is_some());
            (dir.map(Path::to_owned), project.map(|p| p.pointer_captured))
        };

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
        // An added take has to match its clip, which has one setting for all of it: with two,
        // part of it would show two pointers, or none.
        let pointer_captured = base_pointer.unwrap_or(self.pending_cursor.load(Ordering::Relaxed));
        placeholder.pointer_captured = pointer_captured;
        placeholder.cursor = self
            .pending_smooth
            .load(Ordering::Relaxed)
            .then(|| self.new_pointer_style());

        // Latch the recording epoch BEFORE spawning capture/input, so no frame or event that
        // arrives during startup can be stamped earlier than the epoch (a negative time would
        // otherwise slip into normalization / zoom planning).
        let start_qpc = self.clock.now();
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
        if let Err(e) = check_capture(capture.backend(), || capture.error()) {
            capture.stop();
            return Err(e);
        }
        // A failed capture must never rotate away the previous clip.
        let recovery_dir = frame_store::new_session_dir(base_dir.as_deref());
        let prepared = FrameWriter::create(recovery_dir.clone()).and_then(|writer| {
            save_manifest(&recovery_dir, &placeholder).map_err(|e| {
                tracing::error!("creating recording manifest failed: {e}");
                RECORDING_DRIVE_ERROR
            })?;
            let journal = PauseJournal::start(&recovery_dir, start_qpc)?;
            Ok((writer, journal))
        });
        let (writer, journal) = prepared.inspect_err(|_| capture.stop())?;
        self.append_next.store(false, Ordering::Relaxed);
        let previous = std::mem::replace(
            &mut *self.edited.lock().unwrap_or_else(|e| e.into_inner()),
            Edited {
                dir: Some(recovery_dir.clone()),
                ..Edited::default()
            },
        );
        if base_dir.is_none() {
            // An opened project makes room for this take, and leaving its edits was asked about.
            if let Some(dir) = &previous.dir {
                frame_store::clear_edited(dir);
            }
        }
        let base = base_dir.map(|dir| (previous, dir));
        let hides_panel = window.is_some() || capture.backend().hides_excluded_windows();
        #[cfg(target_os = "macos")]
        vuoom_input::mac::record_scale_of(monitor.as_ref().map(|m| (m.x, m.y)));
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
        self.clear_preview();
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
            let mut notice = Some(trouble);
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
                        if write_err.is_some() {
                            notify_trouble(&mut notice);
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
            if write_err.is_some() || ended_early {
                notify_trouble(&mut notice);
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
        self.invalidate_devices();
        let check = self
            .mic_check
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        drop(check);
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
            window_track: window.map(|w| WindowTrack::start(w.hwnd, (w.x, w.y))),
            recovery_dir,
            pauses: Vec::new(),
            journal,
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
        if paused != open {
            // The note is only for recovery after a crash. Pausing hides something the user
            // doesn't want in the video, so it must work with a full disk too.
            if let Err(e) = session.journal.record(now) {
                tracing::warn!("pause not noted for recovery: {e}");
            }
        }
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
        let _storage = self.storage.lock().unwrap_or_else(|e| e.into_inner());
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
        drop(session.journal);
        session.recorder.stop();
        #[cfg(target_os = "macos")]
        vuoom_input::mac::record_scale_of(None);
        let mut audio_failed = std::mem::take(&mut session.audio_failed);
        let (audio_tracks, late, partial) =
            crate::audio::finish(std::mem::take(&mut session.audio));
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
        let mut raw_events: Vec<RawEvent> = session.events_rx.try_iter().collect();
        let mut poll_marks = session.zoom_poll.finish();
        if let Some(track) = session.window_track.take() {
            track.finish().undo(&mut raw_events, &mut poll_marks);
        }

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
        let manifest_error = save_manifest(&session.recovery_dir, &project).err();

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
        } else {
            dropped_frames_warning(dropped, frame_count)
        };
        let resized = session.capture.resized().then(|| {
            "The window changed its size during the recording. The video keeps the size it had at the start."
                .to_string()
        });
        // Sound and camera trouble is worth knowing whatever happened to the picture.
        let warning = [
            resized,
            crate::audio::warning(&audio_failed),
            partial,
            camera_note,
        ]
        .into_iter()
        .fold(warning, combine_warnings);
        let mut warning = warning.or(session.space_warning.take());
        if let Some(e) = manifest_error {
            tracing::error!("final recording manifest failed: {e}");
            warning = combine_warnings(
                warning,
                Some(
                    "Vuoom couldn't keep a safety copy of this take. Save it as a project before you close Vuoom."
                        .into(),
                ),
            );
        }
        if let Some((base, dir)) = session.base.take() {
            let (summary, note) = self.join_take(
                base,
                dir,
                store,
                &project,
                &session.recovery_dir,
                session.start_qpc,
            );
            return Ok(RecordingSummary {
                warning: combine_warnings(warning, note),
                ..summary
            });
        }

        self.install_edited(
            store,
            project,
            track,
            session.start_qpc,
            session.recovery_dir,
        );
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
        base.dir = Some(dir);
        base.clip_rev = self.next_clip_rev();
        *self.edited.lock().unwrap_or_else(|e| e.into_inner()) = base;
        self.invalidate_preview();
    }

    /// Join a finished take onto `base`, the clip it was recorded for, and make that the
    /// loaded clip. Whatever goes wrong, the clip survives and the take stays in its own
    /// folder, where Recover can still find it: the note says so.
    fn join_take(
        &self,
        mut base: Edited,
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
        let mut combined = project.source.clone();
        combined.duration += take.source.duration;
        combined.fps = combined.fps.max(take.source.fps);
        if validate_source(&combined).is_err() {
            self.restore_base(base, dir);
            return (summary(&project, frames_before), Some(JOIN_FAILED.into()));
        }
        let dir = if temporary_store(&dir) {
            // Close the clip's files first: Windows won't rename a folder with an open one in it,
            // and the fallback copies the whole recording.
            base.frames = None;
            base.camera = None;
            let reopen = |dir: &Path| FrameStore::open(dir).ok().map(Arc::new);
            match frame_store::promote_to_session(&dir) {
                Ok(promoted) => {
                    frame_store::clear_edited(&promoted);
                    // An opened project noted it when it was copied in.
                    if let Err(e) = note_epoch(&promoted, base_qpc) {
                        if e.kind() != std::io::ErrorKind::AlreadyExists {
                            tracing::warn!("noting the clip's clock failed: {e}");
                        }
                    }
                    base.frames = reopen(&promoted);
                    promoted
                }
                Err(e) => {
                    tracing::error!("promoting clip failed: {e}");
                    base.frames = reopen(&dir);
                    self.restore_base(base, dir);
                    return (summary(&project, frames_before), Some(JOIN_FAILED.into()));
                }
            }
        } else {
            dir
        };
        let at = project.source.duration;
        let shift = base_qpc + (at * self.clock.freq() as f64).round() as i64 - take_qpc;
        drop(store);
        let staged = crate::audio::stage_append(&project.audio, &dir, &take.audio, take_dir, at);
        let (joined, audio) = match staged.and_then(|audio| {
            frame_store::append_store(&dir, take_dir, shift).map(|store| (store, audio))
        }) {
            Ok(pair) => pair,
            Err(e) => {
                tracing::error!("adding a take failed: {e}");
                let result = summary(&project, frames_before);
                self.restore_base(base, dir);
                return (result, Some(JOIN_FAILED.into()));
            }
        };
        let mut project = (*project).clone();
        project.append(take);
        let saved = audio.commit().and_then(|tracks| {
            project.audio = tracks;
            save_manifest(&dir, &project)
        });
        let note = finish_join(&dir, take_dir, saved, take.camera.is_some());
        let result = summary(&project, joined.len());
        let cached_fps = legacy_rate_estimate(project.source.fps, joined.recs(), self.clock);
        let clip_rev = self.next_clip_rev();
        let mut merged = Edited {
            dir: Some(dir),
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
        self.invalidate_preview();
        (result, note)
    }

    /// Load the built-in sample clip (see `sample.rs`) as if it had just been recorded.
    pub fn load_sample(&self) -> Result<RecordingSummary, String> {
        let _storage = self.storage.lock().unwrap_or_else(|e| e.into_inner());
        self.require_idle()?;
        use crate::sample::{self, FPS, HEIGHT, SECONDS, WIDTH};
        // Build in an unused scratch store so even retrying the sample is safe.
        let dir = self.scratch_for_open()?;
        let writer = FrameWriter::create(dir.clone())?;
        let start_qpc = self.clock.now();
        let tick = self.clock.freq() as f64 / f64::from(FPS);
        let store = sample::write_frames(writer, start_qpc, tick)?;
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
        save_manifest(&dir, &project).map_err(|_| RECORDING_DRIVE_ERROR)?;
        let previous = self.current_dir();
        self.install_edited(store, project, track, start_qpc, dir);
        if let Some(old) = previous.filter(|p| frame_store::is_scratch(p)) {
            let _ = std::fs::remove_dir_all(old);
        }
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
    ///
    /// With `uncropped`, the whole recording is shown, with no crop, frame, zoom or overlays:
    /// what the crop is chosen on. The project itself keeps all of them.
    ///
    /// Returns how the picture's camera moves what is stored for the resting picture (hide
    /// masks), or `None` when a newer seek took over.
    pub fn seek_with_gen(
        &self,
        t: f64,
        max_width: Option<u32>,
        uncropped: bool,
        my_seek: u64,
    ) -> Result<Option<MaskView>, String> {
        let is_stale = || self.seek_gen.load(Ordering::Relaxed) != my_seek;
        if is_stale() {
            return Ok(None);
        }
        // Snapshot the project, track, drag index, frames, epoch and clip revision under a
        // short lock, then release it before the disk read + GPU composite + readback
        // (~50-150ms at 4K) so a scrub never serializes with edits. Cloning the handles
        // together preserves a coherent snapshot the same way the export paths do.
        let (project, track, drags, store, start_qpc, clip_rev) = {
            let edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
            (
                Arc::clone(edited.project.as_ref().ok_or("no recording")?),
                Arc::clone(edited.track.as_ref().ok_or("no recording")?),
                Arc::clone(&edited.preview_drags),
                Arc::clone(edited.frames.as_ref().ok_or("no frames")?),
                edited.start_qpc,
                edited.clip_rev,
            )
        };
        let (project, track) = if uncropped {
            let (project, track) = whole_picture(&project);
            (Arc::new(project), Arc::new(track))
        } else {
            (project, track)
        };
        let gpu = self.gpu()?;
        let preview_gen = self.preview_gen.load(Ordering::SeqCst);
        let idx = nearest_idx(store.recs(), self.clock, start_qpc, t).ok_or("no frames")?;
        let pixels_id = store.pixels_id_at(idx).ok_or("no frames")?;

        let (out_w, out_h) = project.output_dims();
        let max_width = max_width.map(|w| w.max(PREVIEW_MIN_WIDTH));
        let (out_w, out_h) = scaled_dims(out_w, out_h, max_width, false);
        let view = mask_view(&project, &track, out_w, out_h, t);
        let scene = build_preview_scene(&project, &track, out_w, out_h, t, &drags);
        let cam_frames = scene.camera.and_then(|_| self.camera_frames(clip_rev));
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
            return Ok(Some(view));
        }

        let Some(frame) = store.frame_cancellable(idx, &is_stale)? else {
            return Ok(None);
        };
        if is_stale() {
            return Ok(None);
        }
        let cam = cam_idx.and_then(|_| crate::camera::frame_for(&scene, cam_frames.as_deref()));
        let draw = |gpu: &Gpu| {
            // The whole recording has no pictures around it, and an export that is running
            // still needs the ones it was given.
            if !uncropped {
                gpu.sync(&project);
            }
            let rgba = gpu.compositor.composite_scene_with_quality(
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
            drawn(&gpu.compositor, rgba)
        };
        // A device lost while idle shows up on the first frame after it: draw that one again.
        let rgba = match draw(&gpu) {
            Err(_) if gpu.compositor.is_lost() => {
                let fresh = self.gpu()?;
                draw(&fresh)
            }
            result => result,
        }?;
        if is_stale() {
            gpu.compositor.recycle(rgba);
            return Ok(None);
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
        Ok(Some(view))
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
    fn mark_take_kept(&self, rev: u64) {
        let _storage = self.storage.lock().unwrap_or_else(|e| e.into_inner());
        let dir = {
            let edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
            if edited.clip_rev != rev {
                return;
            }
            edited.dir.clone()
        };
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
    ) -> Result<String, String> {
        let out = Path::new(&out_path);
        self.export_cancel.store(false, Ordering::SeqCst);
        let part = ExportPart::reserve(out)?;
        self.export_gif_impl(
            part.0.to_string_lossy().into_owned(),
            fps,
            width,
            quality,
            dither,
            progress,
        )
        .and_then(|rev| {
            let kept = part.finish(out, &self.export_cancel)?;
            self.mark_take_kept(rev);
            Ok(kept.to_string_lossy().into_owned())
        })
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
    ) -> Result<u64, String> {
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
    ) -> Result<String, String> {
        let out = Path::new(&out_path);
        self.export_cancel.store(false, Ordering::SeqCst);
        let part = ExportPart::reserve(out)?;
        self.export_webp_impl(
            part.0.to_string_lossy().into_owned(),
            fps,
            width,
            quality,
            lossless,
            progress,
        )
        .and_then(|rev| {
            let kept = part.finish(out, &self.export_cancel)?;
            self.mark_take_kept(rev);
            Ok(kept.to_string_lossy().into_owned())
        })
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
    ) -> Result<u64, String> {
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
    fn export_snapshot(&self, width: Option<u32>, even: bool) -> Result<ExportSnapshot, String> {
        // Abort any in-flight size estimation so it never competes with the real export.
        self.cancel_estimate();
        let (project, track, store, start_qpc, dir, rev) = {
            let edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
            (
                Arc::clone(edited.project.as_ref().ok_or("no recording")?),
                Arc::clone(edited.track.as_ref().ok_or("no recording")?),
                Arc::clone(edited.frames.as_ref().ok_or("no frames")?),
                edited.start_qpc,
                edited.dir.clone(),
                edited.clip_rev,
            )
        };
        if store.is_empty() {
            return Err("no frames".into());
        }
        let gpu = self.gpu()?;
        gpu.sync(&project);

        let (out_w, out_h) = project.output_dims();
        let (out_w, out_h) = scaled_dims(out_w, out_h, width, even);
        let (src_w, src_h) = (project.source.width, project.source.height);
        gpu.compositor.check_size(src_w, src_h, out_w, out_h)?;
        let bg = background_fill(&project.frame);
        Ok((
            project,
            track,
            store,
            start_qpc,
            gpu,
            (out_w, out_h),
            bg,
            dir,
            rev,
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
    ) -> Result<u64, String>
    where
        E: FnOnce(
            usize,
            &mut dyn FnMut(usize) -> Result<RgbaImage, String>,
            &mut dyn FnMut(usize) -> Result<StreamFrame, String>,
            &Path,
            &dyn Fn(Vec<u8>),
        ) -> Result<(), String>,
    {
        // Keep the backing path stable until all media handles are open.
        let storage = self.storage.lock().unwrap_or_else(|e| e.into_inner());
        let (project, track, store, start_qpc, gpu, (out_w, out_h), bg, _, rev) =
            self.export_snapshot(width, false)?;
        let compositor = &gpu.compositor;
        let drags = DragIndex::new(&project.events);
        let (t0, span, regions, cuts) = out_mapping(&project);
        let timeline = TimelineMap::new(span, &regions, &cuts);
        let d_out = timeline.output_duration();
        let count = playable_frames(d_out, fps)?;
        let cam_frames = self.camera_frames(rev);
        drop(storage);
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
                let idx = nearest_idx_paced(store.recs(), clock, start_qpc, t_src, fps, &project)
                    .ok_or("no frames")?;
                let pixels_id = store.pixels_id_at(idx).ok_or("no frames")?;
                let scene = build_export_scene(&project, &track, out_w, out_h, t_src, fps, &drags);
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
                let img = RgbaImage::new(out_w, out_h, drawn(compositor, rgba)?);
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
                    let (cam_ref, drags) = (&cam_frames, &drags);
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
                            drags,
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
                                    if stream.flush(&mut emit).is_err() {
                                        break;
                                    }
                                    if let Some(e) = stream.take_failure() {
                                        let _ = tx.send(Err(e));
                                        break;
                                    }
                                    if tx.send(Ok(StreamFrame::Repeat)).is_err() {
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
                                    if let Some(e) = stream.take_failure() {
                                        let _ = tx.send(Err(e));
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
                        let _ = stream.flush(&mut emit);
                        if let Some(e) = stream.take_failure() {
                            let _ = tx.send(Err(e));
                        }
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

        if self.export_cancel.load(Ordering::SeqCst) {
            return Err("export cancelled".into());
        }
        result.map(|()| rev)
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
    ) -> Result<String, String> {
        let out = Path::new(&out_path);
        self.export_cancel.store(false, Ordering::SeqCst);
        let part = ExportPart::reserve(out)?;
        let encode = |software: bool| {
            self.export_mp4_impl(
                part.0.to_string_lossy().into_owned(),
                fps,
                width,
                quality,
                audio,
                software,
                progress,
            )
        };
        encode(false)
            .or_else(|e| match e.strip_prefix(HARDWARE_FAILED) {
                Some(why) => {
                    tracing::warn!("hardware MP4 encoder failed ({why}), starting over without it");
                    encode(true)
                }
                None => Err(e),
            })
            .and_then(|rev| {
                let kept = part.finish(out, &self.export_cancel)?;
                self.mark_take_kept(rev);
                Ok(kept.to_string_lossy().into_owned())
            })
            .map_err(|e| {
                tracing::error!("MP4 export failed: {e}");
                e
            })
    }

    #[allow(clippy::too_many_arguments)]
    fn export_mp4_impl(
        &self,
        out_path: String,
        fps: u32,
        width: Option<u32>,
        quality: u8,
        audio: bool,
        software: bool,
        progress: &(dyn Fn(u32, u32) + Sync),
    ) -> Result<u64, String> {
        enum Mp4Msg {
            /// Direct GPU-mapped RGBA -> NV12 frame (`w * h * 3 / 2` bytes, 62.5% smaller than RGBA).
            Nv12(Vec<u8>),
            /// Plain 1:1 frame passed directly from `FrameStore` BGRA -> NV12 (zero 33 MB RGBA copy).
            Bgra(Arc<Vec<u8>>),
            Repeat,
        }

        // Keep the backing path stable until all media handles are open.
        let storage = self.storage.lock().unwrap_or_else(|e| e.into_inner());
        let (project, track, store, start_qpc, gpu, (raw_w, raw_h), bg, dir, rev) =
            self.export_snapshot(width, true)?;
        let compositor = &gpu.compositor;
        let drags = DragIndex::new(&project.events);
        let (out_w, out_h) = crate::mp4::fit_h264(raw_w, raw_h);
        let (t0, span, regions, cuts) = out_mapping(&project);
        let timeline = TimelineMap::new(span, &regions, &cuts);
        let d_out = timeline.output_duration();
        let total = playable_frames(d_out, fps)?;

        let cam_frames = self.camera_frames(rev);
        let mix = match (audio, dir) {
            (true, Some(d)) => crate::audio::Mix::load(&d, &project, t0, span, &regions, &cuts),
            _ => None,
        };

        drop(storage);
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
            let (timeline_ref, cam_ref, drags) = (&timeline, &cam_frames, &drags);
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
                    drags,
                    cancel,
                    &frames_tx,
                );
            });
            let (path, stopped_ref) = (out_path.as_str(), &stopped);
            let encoding = scope.spawn(move || -> Result<(), String> {
                let open = if software {
                    crate::mp4::Mp4Encoder::new_software
                } else {
                    crate::mp4::Mp4Encoder::new
                };
                let mut encoder = open(Path::new(path), out_w, out_h, fps, quality, mix.is_some())?;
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
                            let hardware = encoder.is_hardware();
                            encoder.cancel();
                            return Err(blame_hardware(hardware, hw_err));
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
                                encoder.end_audio()?;
                            }
                        }
                    }
                    progress(i as u32 + 1, total as u32 + 1);
                }
                if cancel.load(Ordering::SeqCst) || stopped_ref.load(Ordering::SeqCst) {
                    encoder.cancel();
                    return Err("export cancelled".into());
                }
                let hardware = encoder.is_hardware();
                encoder
                    .finish(cancel)
                    .map_err(|e| blame_hardware(hardware, e))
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
                        if stream.flush_mapped(&mut emit_mapped).is_err() {
                            break;
                        }
                        frame_err = stream.take_failure();
                        if frame_err.is_some() || rgba_tx.send(Mp4Msg::Repeat).is_err() {
                            break;
                        }
                    }
                    Ok(ReadMsg::Frame(rf)) => {
                        let ReadFrame { frame, scene, cam } = *rf;
                        let cam_img = cam.as_deref().map(Decoded::image);
                        // Zero-copy 1:1 plain fast path: hand BGRA directly to NV12 encoder.
                        if is_plain_1to1(frame.width, frame.height, out_w, out_h, &scene, cam_img) {
                            if stream.flush_mapped(&mut emit_mapped).is_err() {
                                break;
                            }
                            frame_err = stream.take_failure();
                            if frame_err.is_some()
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
                        frame_err = stream.take_failure();
                        if frame_err.is_some() {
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
                let _ = stream.flush_mapped(&mut emit_mapped);
                frame_err = stream.take_failure();
            }
            drop(stream);
            stopped.store(frame_err.is_some(), Ordering::SeqCst);
            drop(rgba_tx);
            let encoded = encoding
                .join()
                .unwrap_or_else(|_| Err("the MP4 encoder stopped unexpectedly".into()));
            frame_err.map_or(encoded, Err)
        });
        if cancel.load(Ordering::SeqCst) {
            return Err("export cancelled".into());
        }
        result?;
        progress(total as u32 + 1, total as u32 + 1);
        Ok(rev)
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
        let mut edited = {
            let guard = self.edited.lock().unwrap_or_else(|e| e.into_inner());
            Edited {
                dir: guard.dir.clone(),
                camera: guard.camera.clone(),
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
        if edited.camera.is_none() {
            edited.camera = self.camera_frames(edited.clip_rev);
        }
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
        playable_frames(d_out, fps)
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
        let gpu = self.gpu()?;
        let compositor = &gpu.compositor;
        let project = edited.project.as_ref().ok_or("no recording")?;
        gpu.sync(project);
        let drags = DragIndex::new(&project.events);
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
        let cam_frames = &edited.camera;

        let mut images = Vec::with_capacity(indices.len());
        let mut prev_key: Option<(FrameKey, RgbaImage)> = None;
        for &i in indices {
            if is_cancelled() {
                return Err("estimate cancelled".into());
            }
            let t_out = (i as f64 / f64::from(fps)).min(d_out);
            let t_src = t0 + timeline.output_to_source(t_out);
            let idx = nearest_idx_paced(
                store.recs(),
                self.clock,
                edited.start_qpc,
                t_src,
                fps,
                project,
            )
            .ok_or("no frames")?;
            let pixels_id = store.pixels_id_at(idx).ok_or("no frames")?;
            let scene = build_export_scene(project, track, out_w, out_h, t_src, fps, &drags);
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
            let img = RgbaImage::new(out_w, out_h, drawn(compositor, rgba)?);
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
    /// It gets `color` and `thickness` when given (the last arrow's look), else the defaults.
    #[allow(clippy::too_many_arguments)]
    pub fn add_arrow(
        &self,
        fx: f64,
        fy: f64,
        tx: f64,
        ty: f64,
        t: f64,
        color: Option<Color>,
        thickness: Option<f32>,
    ) -> Result<u32, String> {
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        snapshot(&mut edited, "");
        let project = Arc::make_mut(edited.project.as_mut().ok_or("no recording")?);
        let id = next_id(project);
        let range = TimeRange::with_fade(t, default_end(t, project.source.duration), 0.2);
        project.arrows.push(ArrowAnnotation {
            id,
            from: DVec2::new(fx, fy),
            to: DVec2::new(tx, ty),
            color: color.unwrap_or(Color::rgb(0.95, 0.25, 0.25)),
            thickness: thickness.map_or(0.006, |t| t.clamp(0.001, 0.05)),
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

    /// Keep annotations on the same source pixels when the crop changes.
    pub fn set_crop(&self, crop: Option<CropRect>) -> Result<(), String> {
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        let crop = crop.and_then(CropRect::sanitized);
        if edited.project.as_ref().ok_or("no recording")?.crop != crop {
            snapshot(&mut edited, "");
            let project = Arc::make_mut(edited.project.as_mut().ok_or("no recording")?);
            // Fixed zooms stay on what they point at, like everything else. That may be outside
            // the new crop: the camera then stops at its edge, and a wider crop brings it back.
            let was = project.crop.unwrap_or_else(CropRect::full);
            let now = crop.unwrap_or_else(CropRect::full);
            for zoom in &mut project.zooms {
                if let ZoomMode::Manual { pos } = &mut zoom.mode {
                    pos.x = (was.x + pos.x * was.w - now.x) / now.w;
                    pos.y = (was.y + pos.y * was.h - now.y) / now.h;
                }
            }
            relayout(project, |p| p.crop = crop);
            resimulate(&mut edited);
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
        // Only clicks the crop still shows are worth zooming to.
        let mut events = camera_events(&project.events, project.crop).into_owned();
        events.retain(|e| {
            e.pos()
                .is_none_or(|p| (0.0..=1.0).contains(&p.x) && (0.0..=1.0).contains(&p.y))
        });
        let zooms = plan_zooms_from_clicks(&events, duration, &cfg);
        project.zooms = zooms.clone();
        project.zoom_config = cfg;
        resimulate(&mut edited);
        Ok(zooms)
    }

    /// Snapshot everything the editor timeline binds to.
    pub fn clip_state(&self) -> Result<ClipState, String> {
        let edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        Self::clip_snapshot(&edited)
    }

    fn clip_snapshot(edited: &Edited) -> Result<ClipState, String> {
        let project = edited.project.as_ref().ok_or("no recording")?;
        let (out_width, out_height) = project.output_dims();
        Ok(ClipState {
            name: project.display_name.clone(),
            duration: project.source.duration,
            crop: project.crop,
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
            source_width: project.source.width,
            source_height: project.source.height,
            undo_depth: edited.undo.len(),
            redo_depth: edited.redo.len(),
        })
    }

    /// The loaded clip's webcam frames, opened on first use; `None` when it has no camera.
    fn camera_frames(&self, rev: u64) -> Option<Arc<crate::camera::Frames>> {
        let (project, dir) = {
            let edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
            if edited.clip_rev != rev {
                return None;
            }
            edited.project.as_ref()?.camera?;
            if let Some(frames) = &edited.camera {
                return Some(Arc::clone(frames));
            }
            edited.backing().ok()?
        };
        let frames = crate::camera::frames_for(&project, Some(&dir))?;
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        if edited.clip_rev != rev {
            return None;
        }
        Some(Arc::clone(
            edited.camera.get_or_insert_with(|| Arc::new(frames)),
        ))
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
    pub fn set_camera_preview(&self, request: u64, on: bool) -> Result<(), String> {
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
            .preview((on && choice.on).then_some(choice.device), || {
                current_request(&self.camera_request, request)
            })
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
    pub fn captions_begin(&self) -> Result<CaptionJob, String> {
        if !vuoom_captions::cpu_supported() {
            return Err(CAPTIONS_CPU.into());
        }
        let edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        let project = edited.project.as_ref().ok_or("no recording")?;
        let track = speech_track(project).ok_or(NO_SPEECH_TRACK)?.clone();
        self.captions_cancel.store(false, Ordering::SeqCst);
        Ok(CaptionJob {
            cancel: Arc::clone(&self.captions_cancel),
            dir: edited.dir.clone().ok_or("no recording")?,
            track,
            rev: edited.clip_rev,
        })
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
        job: CaptionJob,
    ) -> Result<Vec<Caption>, String> {
        let still_open = || {
            let _storage = self.storage.lock().unwrap_or_else(|e| e.into_inner());
            job.check(&self.edited.lock().unwrap_or_else(|e| e.into_inner()))
        };
        still_open()?;
        // Without the lock, like the preview's sound: cleaning it up can take a while.
        let pcm = crate::audio::track_pcm(&job.dir, &job.track);
        still_open()?;
        let pcm = pcm?;
        let audio = vuoom_captions::to_16k_mono(&pcm);
        drop(pcm);
        let language = language.filter(|l| !l.is_empty() && l != "auto");
        let heard = vuoom_captions::transcribe(
            model,
            &audio,
            language.as_deref(),
            progress,
            Arc::clone(&job.cancel),
        )
        .inspect_err(|e| {
            // A model that can't be loaded may have been damaged on the disk since it was
            // downloaded. Then it goes, so that the next try fetches it again.
            if e.starts_with(vuoom_captions::LOAD_FAILED) {
                crate::captions::discard_if_damaged(model);
            }
        })?;
        tracing::info!(
            "captions: {} words, language {:?}",
            heard.words.len(),
            heard.language
        );
        let captions = to_captions(&vuoom_captions::group(&heard.words), job.track.offset);
        if captions.is_empty() {
            return Err("Vuoom didn't hear any speech in this take.".into());
        }
        // Listening takes minutes: if another clip was loaded or recorded meanwhile, these
        // captions belong to a clip that is gone, so don't put them on the new one.
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        job.check(&edited)?;
        snapshot(&mut edited, "");
        Arc::make_mut(edited.project.as_mut().ok_or("no recording")?)
            .captions
            .clone_from(&captions);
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
        // Whole or not at all: this may replace captions the user corrected by hand.
        let part = path.with_file_name(format!("{PART_NAME}{:x}.srt", short_id()));
        std::fs::write(&part, vuoom_captions::srt::srt(&cues))
            .and_then(|()| std::fs::rename(&part, path))
            .map_err(|e| {
                let _ = std::fs::remove_file(&part);
                format!("couldn't save the captions: {e}")
            })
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
            let frame = frame_for_preset(preset, &p.frame.background);
            relayout(p, |p| p.frame = frame);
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
            relayout(p, |p| p.frame.padding = padding);
            p.frame.corner_radius = corner_radius.clamp(0.0, 0.08);
            p.frame.shadow.strength = shadow.clamp(0.0, 1.0);
            Ok(())
        })
    }

    /// Use the picture at `path` (any format Windows can read) as the backdrop behind a
    /// framed recording. The picture is read first, so a file that isn't one is refused.
    pub fn set_background_image(&self, path: &str) -> Result<(), String> {
        load_backdrop(path)?;
        self.reload_picture(|gpu| &gpu.backdrop);
        self.with_project("", |p| {
            p.frame.background = Background::Image {
                path: path.to_owned(),
            };
            Ok(())
        })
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
        edited.edit(&format!("speed:{index}"), |project| {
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
        })
    }

    /// Delete the speed region at `index`. Returns the updated list.
    pub fn delete_speed_region(&self, index: usize) -> Result<Vec<SpeedRegion>, String> {
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        edited.edit("", |project| {
            if index >= project.speed_regions.len() {
                return Err("no such speed region".into());
            }
            project.speed_regions.remove(index);
            Ok(project.speed_regions.clone())
        })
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
        edited.edit(&format!("cut:{index}"), |project| {
            let d = project.source.duration;
            let s = start.min(end).clamp(0.0, (d - 0.1).max(0.0));
            let e = end.max(start).clamp(s + 0.1, d.max(s + 0.1));
            let c = project.cuts.get_mut(index).ok_or("no such cut")?;
            *c = Trim { start: s, end: e };
            sort_cuts(&mut project.cuts);
            Ok(project.cuts.clone())
        })
    }

    /// Restore the cut at `index` (the section plays again). Returns the updated list.
    pub fn delete_cut(&self, index: usize) -> Result<Vec<Trim>, String> {
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        edited.edit("", |project| {
            if index >= project.cuts.len() {
                return Err("no such cut".into());
            }
            project.cuts.remove(index);
            Ok(project.cuts.clone())
        })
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
        let zooms = edited.edit("", |project| {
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
            if vuoom_zoom::insert_sorted(&mut project.zooms, kf, d).is_none() {
                return Err("no room for a zoom segment here".into());
            }
            Ok(project.zooms.clone())
        })?;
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
        let zooms = edited.edit(&format!("zoom:{index}"), |project| {
            let d = project.source.duration;
            if !vuoom_zoom::resize(&mut project.zooms, index, start, end, d) {
                return Err("no such zoom segment".into());
            }
            if let Some(kf) = project.zooms.get_mut(index) {
                kf.amount = amount.clamp(1.1, 4.0);
            }
            vuoom_zoom::sort_by_start(&mut project.zooms);
            Ok(project.zooms.clone())
        })?;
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
        let zooms = edited.edit(&format!("focus:{index}"), |project| {
            let kf = project.zooms.get_mut(index).ok_or("no such zoom segment")?;
            kf.mode = match focus {
                Some((x, y)) => ZoomMode::Manual {
                    pos: DVec2::new(x.clamp(0.0, 1.0), y.clamp(0.0, 1.0)),
                },
                None => ZoomMode::Auto,
            };
            Ok(project.zooms.clone())
        })?;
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
        let zooms = edited.edit("", |project| {
            let kf = project.zooms.get_mut(index).ok_or("no such zoom segment")?;
            kf.style = style;
            Ok(project.zooms.clone())
        })?;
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
        let zooms = edited.edit("", |project| {
            vuoom_zoom::remove(&mut project.zooms, index).ok_or("no such zoom segment")?;
            Ok(project.zooms.clone())
        })?;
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
        group: Option<&str>,
    ) -> Result<(), String> {
        // Typing, the size slider, and position drags all fire per keystroke / per pointer
        // event, coalesce each run into one undo step. Style toggles stay discrete.
        let tag = if let Some(group) = group {
            group.to_string()
        } else if text.is_some() {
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

    // The edits below take an optional `group`: an undo tag shared by everything one gesture
    // changes (a group being moved or recolored), which is then undone in one step.

    /// Move an arrow's endpoints.
    pub fn update_arrow(
        &self,
        id: u32,
        fx: f64,
        fy: f64,
        tx: f64,
        ty: f64,
        group: Option<&str>,
    ) -> Result<(), String> {
        // Geometry edits can stream during a drag, coalesce a run into one undo step.
        self.with_project(group.unwrap_or(&format!("geo:arrow:{id}")), |p| {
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
    pub fn update_box(
        &self,
        id: u32,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
        group: Option<&str>,
    ) -> Result<(), String> {
        // Geometry edits can stream during a drag, coalesce a run into one undo step.
        self.with_project(group.unwrap_or(&format!("geo:box:{id}")), |p| {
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
    pub fn update_stroke(
        &self,
        id: u32,
        points: &[[f64; 2]],
        group: Option<&str>,
    ) -> Result<(), String> {
        if points.is_empty() {
            return Err("a stroke needs at least one point".into());
        }
        // Geometry edits can stream during a drag, coalesce a run into one undo step.
        self.with_project(group.unwrap_or(&format!("geo:stroke:{id}")), |p| {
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
    pub fn set_annotation_color(
        &self,
        id: u32,
        r: f64,
        g: f64,
        b: f64,
        group: Option<&str>,
    ) -> Result<(), String> {
        let (r, g, b) = (r as f32, g as f32, b as f32);
        // The color picker streams values while dragging, coalesce into one undo step.
        // Preserve each element's current alpha so recoloring a highlighter keeps its opacity.
        self.with_project(group.unwrap_or(&format!("color:{id}")), |p| {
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
    pub fn set_annotation_opacity(
        &self,
        id: u32,
        a: f64,
        group: Option<&str>,
    ) -> Result<(), String> {
        let alpha = (a as f32).clamp(0.0, 1.0);
        self.with_project(group.unwrap_or(&format!("opacity:{id}")), |p| {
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
        group: Option<&str>,
    ) -> Result<(), String> {
        // The thickness slider streams values while dragging, coalesce per element.
        self.with_project(group.unwrap_or(&format!("style:{id}")), |p| {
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
    pub fn update_annotation_range(
        &self,
        id: u32,
        start: f64,
        end: f64,
        group: Option<&str>,
    ) -> Result<(), String> {
        // Timeline band drags stream this per pointer event, coalesce into one undo step.
        self.with_project(group.unwrap_or(&format!("range:{id}")), |p| {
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
    /// `quiet` names it for good, without an undo step: the name it was just saved under.
    pub fn set_project_name(&self, name: &str, quiet: bool) -> Result<Option<String>, String> {
        let trimmed = name.trim();
        let next = (!trimmed.is_empty()).then(|| trimmed.to_string());
        // The first name a take gets isn't an edit: undoing it would leave it without one.
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(project) = edited.project.as_mut() {
            if quiet || project.display_name.is_none() {
                Arc::make_mut(project).display_name.clone_from(&next);
                if quiet {
                    // Undoing an earlier edit must not bring the old name back.
                    let Edited { undo, redo, .. } = &mut *edited;
                    for step in undo.iter_mut().map(|(_, p)| p).chain(redo) {
                        step.display_name.clone_from(&next);
                    }
                }
                return Ok(next);
            }
        }
        drop(edited);
        self.with_project("", |p| {
            p.display_name = next.clone();
            Ok(())
        })?;
        Ok(next)
    }

    /// Update only the persisted `display_name` in a closed `.vuoom` bundle's manifest
    /// without loading or rewriting its frames.
    pub fn rename_project_bundle(&self, dir: &Path, name: &str) -> Result<Option<String>, String> {
        let _storage = self.storage.lock().unwrap_or_else(|e| e.into_inner());
        let trimmed = name.trim();
        let next = (!trimmed.is_empty()).then(|| trimmed.to_string());
        let mut project = bundle::read_manifest(dir)?;
        project.display_name = next.clone();
        let json = project.to_json().map_err(|e| e.to_string())?;
        frame_store::write_manifest(dir, &json)
            .map_err(|e| format!("couldn't rename project: {e}"))?;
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
        let mut saved = self.storage.lock().unwrap_or_else(|e| e.into_inner());
        // Snapshot the project + the store's location under a short lock, then release it so
        // the file copy below never freezes scrubbing/editing. An edit that lands mid-save just
        // means the bundle captures the pre-edit project, a self-consistent snapshot.
        let (project, start_qpc, src, clip_rev, edits) = {
            let edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
            edited.frames.as_ref().ok_or("no recording")?;
            (
                edited.project.as_ref().ok_or("no recording")?.clone(),
                edited.start_qpc,
                edited.dir.clone().ok_or("no recording")?,
                edited.clip_rev,
                edited.edits,
            )
        };
        let source = bundle::MediaSource::capture(&src, clip_rev, start_qpc, &project);
        if saved
            .as_ref()
            .is_some_and(|last| last.matches(dir, source.as_ref()))
        {
            // The manifest is the only entry that can differ. Its synced temporary file
            // and atomic rename keep the previous save usable if writing fails.
            let json = project.to_json().map_err(|e| e.to_string())?;
            if let Some(free) = frame_store::free_space_bytes(dir) {
                bundle::check_space(free, json.len() as u64, "save this project")?;
            }
            frame_store::write_manifest(dir, &json).map_err(|e| e.to_string())?;
        } else {
            // Nothing is written until the drive has room for the whole project, and the new
            // save goes into a folder beside `dir` that is swapped in once complete: a save cut
            // off half way (full disk, crash) never touches an earlier save of this project.
            if let Some(free) = frame_store::free_space_bytes(dir) {
                let need = frame_store::dir_size(&src);
                bundle::check_space(free, need, "save this project")?;
            }
            let staging = bundle::reserve_folder(dir, "saving")?;
            if let Err(e) = self.write_bundle(&project, start_qpc, &src, &staging) {
                let _ = std::fs::remove_dir_all(&staging);
                return Err(e);
            }
            let media = source.and_then(|source| source.staged(&staging, dir));
            bundle::swap_in(&staging, dir)?;
            *saved = media;
        }
        // However it was saved, these edits need no recovery any more.
        frame_store::mark_kept(&src);
        frame_store::clear_edited(&src);
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        if edited.clip_rev == clip_rev {
            edited.saved_edits = edits;
            // A sample is a project like any other from now on.
            edited.opened = true;
        }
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
        frame_store::write_manifest(dir, &json).map_err(|e| e.to_string())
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
        let _storage = self.storage.lock().unwrap_or_else(|e| e.into_inner());
        self.require_idle()?;
        let mut project = bundle::read_manifest(dir)?;
        validate_source(&project.source)?;
        // Before anything is copied or kept for recovery.
        let note = drop_network_pictures(&mut project);
        let frames_dir = dir.join("frames");
        let mut summary = if frame_store::has_store(&frames_dir) {
            self.open_store_bundle(project, dir)?
        } else if frames_dir.join("index.json").is_file() {
            self.open_png_bundle(project, &frames_dir)?
        } else {
            return Err("This project's frames are missing, so it can't be opened.".into());
        };
        summary.warning = combine_warnings(summary.warning, note);
        Ok(summary)
    }

    /// The scratch dir an open copies into: the one the current clip isn't reading from,
    /// emptied. Opening never writes where the current clip lives, so a failed open leaves
    /// it playable.
    fn scratch_for_open(&self) -> Result<PathBuf, String> {
        let current = self.current_dir();
        let target = frame_store::free_scratch_dir(current.as_deref());
        frame_store::empty_scratch(&target).map_err(|_| RECORDING_DRIVE_ERROR)?;
        Ok(target)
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
        let target = self.scratch_for_open()?;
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
        save_manifest(target, project).map_err(|_| RECORDING_DRIVE_ERROR)?;
        // If this copy has to be recovered, its sound and zooms are laid out from here.
        note_epoch(target, base).map_err(|_| RECORDING_DRIVE_ERROR)?;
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
        let target = self.scratch_for_open()?;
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
            if !fi.matches(&img) {
                tracing::warn!(frame = fi.n, "skipping a frame with mismatched dimensions");
                skipped += 1;
                continue;
            }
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
        save_manifest(&target, &project).map_err(|_| RECORDING_DRIVE_ERROR)?;
        note_epoch(&target, base).map_err(|_| RECORDING_DRIVE_ERROR)?;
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
        let previous = self.current_dir();
        validate_source(&project.source)?;
        let track = camera_track(&project);
        let summary = RecordingSummary {
            duration: project.source.duration,
            frames: store.len(),
            zooms: project.zooms.len(),
            auto_zooms: false,
            warning: None,
        };
        self.install_edited(store, project, track, base, dir.clone());
        self.edited.lock().unwrap_or_else(|e| e.into_inner()).opened = true;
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
        let _storage = self.storage.lock().unwrap_or_else(|e| e.into_inner());
        let ((project, dir), unsaved) = {
            let edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
            let unsaved = edited.opened && edited.edits != edited.saved_edits;
            (edited.backing()?, unsaved)
        };
        save_manifest(&dir, &project)?;
        if unsaved {
            frame_store::mark_edited(&dir);
        }
        Ok(())
    }

    /// The user chose not to save an opened project's edits: don't offer them again, not even
    /// after a backup of them that is running now or still to come.
    pub fn forget_edits(&self) {
        let _storage = self.storage.lock().unwrap_or_else(|e| e.into_inner());
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        edited.saved_edits = edited.edits;
        if let Some(dir) = &edited.dir {
            frame_store::clear_edited(dir);
        }
    }

    /// Whether a recoverable session (frames + manifest from a crash or accidental close)
    /// is sitting in the recovery directory. Returns its duration in seconds.
    pub fn recovery_available(&self) -> Option<f64> {
        // The most recent recoverable session that isn't the one already loaded in the editor.
        let active = self.current_dir();
        let (_, project, store) = recoverable(active.as_deref())?;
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
    pub fn take_at_risk(&self, add: Option<bool>) -> Option<f64> {
        let protect = self
            .edited
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .protected_dir(add.unwrap_or(false))
            .map(Path::to_owned);
        let dir = frame_store::take_at_risk(protect.as_deref())?;
        if let Some(duration) = std::fs::read_to_string(frame_store::project_path(&dir))
            .ok()
            .and_then(|json| Project::from_json(&json).ok())
            .map(|project| project.source.duration)
            .filter(|d| *d > 0.0)
        {
            return Some(duration);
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
        let _storage = self.storage.lock().unwrap_or_else(|e| e.into_inner());
        self.require_idle()?;
        let active = self.current_dir();
        let (dir, mut project, store) =
            recoverable(active.as_deref()).ok_or("no recoverable session")?;
        let first = *store.recs().first().ok_or("no recoverable session")?;

        // Takes from before 2.9 have no note of the clock's zero: the first frame stands in for
        // it, and their sound and camera shift with it.
        let noted = read_pauses(&dir);
        let shifted = noted.is_none();
        let (start_qpc, pauses) = noted.unwrap_or((first.qpc, Vec::new()));

        // A take recovered from a hard crash carries only the startup placeholder manifest,
        // no real dimensions or duration (and no post-processed events/zooms). Rebuild the
        // source metadata from the frames that survived so the clip is actually openable. A
        // cleanly stopped session already has these filled in, so leave those untouched.
        if shifted || is_placeholder(&project) {
            crate::audio::recover(&dir, &mut project, start_qpc);
            crate::camera::recover(&dir, &mut project, start_qpc);
        }
        if is_placeholder(&project) {
            let last = store.recs().last().ok_or("no recoverable session")?.qpc;
            // A still screen sends no frames, while the voice and the camera went on over it:
            // the last picture stays up for as long as they did, as when a take is stopped.
            let duration = (last.saturating_sub(start_qpc).max(0) as f64
                / self.clock.freq() as f64)
                .max(crate::audio::recorded_until(&dir, &project.audio))
                .max(crate::camera::recorded_until(&dir, project.camera.as_ref()));
            project.cuts = pauses_to_cuts(&pauses, self.clock, start_qpc, duration);
            project.source.width = first.w;
            project.source.height = first.h;
            project.source.duration = duration;
            // Older crash manifests lacked the recording rate.
            if project.source.fps <= 0.0 {
                project.source.fps = recorded_fps(store.recs(), self.clock).unwrap_or(60.0);
            }
        }

        validate_source(&project.source)?;
        let warning = drop_network_pictures(&mut project);
        let track = camera_track(&project);
        let summary = RecordingSummary {
            duration: project.source.duration,
            frames: store.len(),
            zooms: project.zooms.len(),
            auto_zooms: false,
            warning,
        };
        // The recovered take is now the loaded clip, so later recovery checks skip it and
        // surface the *previous* session instead.
        self.install_edited(store, project, track, start_qpc, dir);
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
        let _storage = self.storage.lock().unwrap_or_else(|e| e.into_inner());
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
        let keep = self.current_dir();
        Ok(frame_store::clear_recovery(keep.as_deref()))
    }

    /// Commit the edit and its undo snapshot together after validation.
    /// `tag` controls undo coalescing, see [`snapshot`].
    fn with_project<F>(&self, tag: &str, f: F) -> Result<(), String>
    where
        F: FnOnce(&mut Project) -> Result<(), String>,
    {
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        edited.edit(tag, f)
    }

    /// Revert the most recent edit. Returns `false` if there is nothing to undo.
    pub fn undo(&self) -> Result<bool, String> {
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        let Some((_, prev)) = edited.undo.pop() else {
            return Ok(false);
        };
        let cur = edited.restore_edits(prev)?;
        edited.redo.push(cur);
        edited.last_edit = None;
        Ok(true)
    }

    /// Re-apply the most recently undone edit. Returns `false` if there is nothing to redo.
    pub fn redo(&self) -> Result<bool, String> {
        let mut edited = self.edited.lock().unwrap_or_else(|e| e.into_inner());
        let Some(next) = edited.redo.pop() else {
            return Ok(false);
        };
        let cur = edited.restore_edits(next)?;
        edited.undo.push((String::new(), cur));
        edited.last_edit = None;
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
    project: &Project,
) -> Option<usize> {
    if recs.is_empty() {
        return None;
    }
    let eps = (0.2 / f64::from(fps.max(1))).min(0.003);
    let ticks = |s: f64| (s * clock.freq() as f64).round() as i64;
    let before = |limit: i64| recs.partition_point(|r| r.qpc.saturating_sub(start_qpc) < limit);
    // Looking ahead must not show a frame early that is about to be cut out or covered. What
    // was on screen before the edge is a different matter: a still screen keeps the frame it
    // had, also when that frame arrived during a cut.
    let masks = project.highlights.iter();
    let masks = masks.filter(|h| h.shape == HighlightShape::Mask);
    let edge = (project.cuts.iter().map(|c| c.start))
        .chain(masks.map(|h| h.range.start))
        .chain([project.active_range().1])
        .filter(|&edge| edge > t)
        .fold(f64::INFINITY, f64::min);
    let after = if edge <= t + eps {
        before(ticks(edge))
    } else {
        before(ticks(t + eps) + 1)
    };
    Some(after.saturating_sub(1))
}

/// Change the crop or the frame, keeping every annotation on the pixels it points at (or
/// hides). Points may land outside the picture: the renderer clips them, and changing back
/// brings the original shapes back.
fn relayout(project: &mut Project, change: impl FnOnce(&mut Project)) {
    // Where the whole picture sits in the output, as `output = source * scale + offset`.
    let layout = |p: &Project| {
        let (w, h) = p.output_dims();
        let l = vuoom_render::compute_layout(
            w,
            h,
            &p.frame,
            &vuoom_zoom::CameraState::default(),
            p.crop,
            p.effective_source_dims(),
        );
        let (src, dst) = (l.src_rect, l.dst_rect);
        let size = DVec2::new(f64::from(w), f64::from(h));
        let scale = DVec2::new(dst.w / src.w, dst.h / src.h) / size;
        let offset = DVec2::new(dst.x, dst.y) / size - DVec2::new(src.x, src.y) * scale;
        (scale, offset)
    };
    let (before, origin) = layout(project);
    change(project);
    let (after, offset) = layout(project);
    if (before, origin) == (after, offset) {
        return;
    }
    let map = |point: DVec2| (point - origin) / before * after + offset;
    for text in &mut project.texts {
        text.pos = map(text.pos);
    }
    for arrow in &mut project.arrows {
        arrow.from = map(arrow.from);
        arrow.to = map(arrow.to);
    }
    for highlight in &mut project.highlights {
        let r = &mut highlight.rect;
        let a = map(DVec2::new(r.x, r.y));
        let b = map(DVec2::new(r.x + r.w, r.y + r.h));
        *r = Rect {
            x: a.x,
            y: a.y,
            w: b.x - a.x,
            h: b.y - a.y,
        };
    }
    for stroke in &mut project.strokes {
        for point in &mut stroke.points {
            *point = map(*point);
        }
    }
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
        edited.track = Some(Arc::new(camera_track(p)));
    }
}

/// The camera's path through a clip.
fn camera_track(p: &Project) -> CameraTrack {
    simulate(
        &camera_events(&p.events, p.crop),
        &p.zooms,
        p.source.duration,
        p.source.fps.max(1.0),
        &p.zoom_config,
    )
}

/// The input log as the camera sees it. The camera moves inside the crop, so positions count
/// from the crop's corner; one outside pulls the camera no further than the crop's edge.
fn camera_events(events: &[InputEvent], crop: Option<CropRect>) -> Cow<'_, [InputEvent]> {
    let Some(c) = crop.filter(|c| !c.is_full()) else {
        return Cow::Borrowed(events);
    };
    let (corner, size) = (DVec2::new(c.x, c.y), DVec2::new(c.w, c.h));
    let inside = |pos: DVec2| (pos - corner) / size;
    Cow::Owned(events.iter().map(|e| e.placed(inside)).collect())
}

fn playable_frames(duration: f64, fps: u32) -> Result<usize, String> {
    let count = (duration * f64::from(fps)).ceil() as usize;
    if count == 0 {
        return Err("Nothing is left to export: the whole clip is cut or trimmed away.".into());
    }
    Ok(count)
}

/// The output-timeline mapping inputs: the trim start `t0`, the trimmed span, and the
/// speed regions + cuts clipped and shifted into trim-local coordinates. An output time
/// maps to source time via `t0 + output_to_source(t_out, span, &regions, &cuts)`.
fn out_mapping(project: &Project) -> (f64, f64, Vec<SpeedRegion>, Vec<Trim>) {
    let (t0, t1) = project.active_range();
    let span = (t1 - t0).max(0.0);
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

/// Decode a picture the user chose, as BGRA. Windows reads every common format itself;
/// elsewhere it is JPEG and PNG.
fn decode_picture(bytes: &[u8]) -> Result<Picture, String> {
    let decoded = if cfg!(not(windows)) && bytes.starts_with(b"\x89PNG") {
        vuoom_encode::decode_png(bytes)
            .map(|img| (img.width, img.height, swizzle_rb(&img.pixels)))
            .map_err(|e| e.to_string())
    } else {
        vuoom_camera::jpeg::decode_bgra(bytes)
    };
    decoded.map_err(|e| {
        tracing::warn!("reading a picture failed: {e}");
        "That file isn't a picture Vuoom can read.".into()
    })
}

/// The largest picture file worth opening.
const PICTURE_FILE_MAX: u64 = 128 << 20;

fn read_picture(path: &str) -> Result<Vec<u8>, String> {
    let unreadable = |e: std::io::Error| format!("Can't open the picture: {e}");
    let info = std::fs::metadata(path).map_err(unreadable)?;
    if !info.is_file() || info.len() > PICTURE_FILE_MAX {
        return Err("That file isn't a picture Vuoom can read.".into());
    }
    std::fs::read(path).map_err(unreadable)
}

/// Whether opening `path` would reach out to another computer. On Windows that also hands it
/// the user's sign-in, so a project file must not be able to cause it.
fn is_network_path(path: &str) -> bool {
    let path = path.replace('/', "\\");
    // The ways into Windows' own names for things. Only a plain path on a drive behind one is
    // this computer: a `..` in it could climb out to the share names beside the drives.
    let device = [r"\\?\", r"\\.\", r"\??\"]
        .iter()
        .find_map(|prefix| path.strip_prefix(prefix));
    match device {
        Some(rest) => {
            let on_drive =
                matches!(rest.as_bytes(), [d, b':', b'\\', ..] if d.is_ascii_alphabetic());
            !on_drive || rest.split('\\').any(|part| part == "..")
        }
        None => path.starts_with(r"\\"),
    }
}

/// Leave out pictures an opened project points at on the network. Returns the note for the
/// user when there was one.
fn drop_network_pictures(project: &mut Project) -> Option<String> {
    let mut dropped = false;
    if let Background::Image { path } = &project.frame.background {
        if is_network_path(path) {
            project.frame.background = Background::Solid(Color::BLACK);
            dropped = true;
        }
    }
    if let Some(cursor) = &mut project.cursor {
        if cursor.image_path().is_some_and(is_network_path) {
            cursor.look = PointerLook::default();
            cursor.image = None;
            dropped = true;
        }
    }
    dropped.then(|| {
        "This project uses a picture from the network, so it was left out. Choose the picture again to use it.".into()
    })
}

/// Read a backdrop picture (any format Windows can read) as BGRA, shrunk by a whole factor
/// until its longest side fits [`BACKDROP_MAX`].
fn load_backdrop(path: &str) -> Result<(u32, u32, Vec<u8>), String> {
    let bytes = read_picture(path)?;
    let (w, h, px) = decode_picture(&bytes)?;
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
    let bytes = read_picture(path)?;
    let (w, h, px) = decode_picture(&bytes)?;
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
fn pointer_picture(path: &str) -> Result<PointerPicture, String> {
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
    let timeline = TimelineMap::new(span, &regions, &cuts);
    let to_out = |t: f64| timeline.source_to_output(t - t0);
    project
        .captions
        .iter()
        .filter(|c| !c.text.trim().is_empty())
        .map(|c| vuoom_captions::Cue {
            start: to_out(c.range.start),
            end: to_out(c.range.end),
            // A blank line inside a caption would end it there in an .srt file, and the rest
            // of its words would be taken for the next one's number.
            text: c
                .text
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>()
                .join("\n"),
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
type ExportSnapshot = (
    Arc<Project>,
    Arc<CameraTrack>,
    Arc<FrameStore>,
    i64,
    Arc<Gpu>,
    (u32, u32),
    BgFill,
    Option<PathBuf>,
    u64,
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
    drags: &OnceLock<DragIndex>,
) -> vuoom_render::Scene {
    let options = SceneOptions {
        skip_svg: true,
        drag_index: project
            .cursor
            .as_ref()
            .map(|_| drags.get_or_init(|| DragIndex::new(&project.events))),
        ..SceneOptions::default()
    };
    build_scene_with_options(project, track, out_w, out_h, t, options)
}

/// The scene of one exported frame, with everything the editor draws over its preview.
fn build_export_scene(
    project: &Project,
    track: &CameraTrack,
    out_w: u32,
    out_h: u32,
    t: f64,
    fps: u32,
    drags: &DragIndex,
) -> vuoom_render::Scene {
    let options = SceneOptions {
        output_fps: Some(f64::from(fps)),
        drag_index: Some(drags),
        ..SceneOptions::default()
    };
    build_scene_with_options(project, track, out_w, out_h, t, options)
}

/// The recording on its own, all of it: what the crop is chosen on. Hide masks stay, since
/// what they cover must not come up on screen while someone is watching.
fn whole_picture(project: &Project) -> (Project, CameraTrack) {
    let mut whole = Project::new(project.source.clone());
    whole.crop = project.crop;
    whole.frame = project.frame.clone();
    whole.highlights = project.highlights.clone();
    whole.highlights.retain(|h| h.shape == HighlightShape::Mask);
    relayout(&mut whole, |p| {
        p.crop = None;
        p.frame = FrameStyle::default();
    });
    // A camera that never moves, however long the recording is.
    let track = simulate(&[], &[], 0.0, 60.0, &ZoomConfig::default());
    (whole, track)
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
    drags: &DragIndex,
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
        let Some(idx) = nearest_idx_paced(store.recs(), clock, start_qpc, t_src, fps, project)
        else {
            let _ = tx.send(Err("no frames".into()));
            break;
        };
        let Some(pixels_id) = store.pixels_id_at(idx) else {
            let _ = tx.send(Err("no frames".into()));
            break;
        };
        let scene = build_export_scene(project, track, out_w, out_h, t_src, fps, drags);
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

    #[test]
    fn a_project_file_cannot_reach_out_to_the_network() {
        for path in [
            r"\\server\share\a.png",
            "//server/share/a.png",
            r"\/server/a.png",
            r"\\?\UNC\server\a.png",
            r"\??\UNC\server\share\a.png",
            r"\\.\C:\..\UNC\server\share\a.png",
            "//./C:/../UNC/server/share/a.png",
            r"\\.\UNC\server\share\a.png",
            r"\\?\GLOBALROOT\Device\Mup\server\share\a.png",
        ] {
            assert!(is_network_path(path), "{path}");
        }
        for path in [
            r"C:\a.png",
            r"C:\pictures\..\a.png",
            "/Users/me/a.png",
            r"\\?\C:\a.png",
            r"\\.\D:\a..b\c.png",
            "a.png",
        ] {
            assert!(!is_network_path(path), "{path}");
        }
        let mut project = Project::new(SourceInfo {
            path: String::new(),
            width: 100,
            height: 100,
            fps: 60.0,
            duration: 1.0,
        });
        assert!(drop_network_pictures(&mut project).is_none());
        project.frame.background = Background::Image {
            path: "//server/share/a.png".into(),
        };
        assert!(drop_network_pictures(&mut project).is_some());
        assert_eq!(project.frame.background, Background::Solid(Color::BLACK));
    }

    #[test]
    fn the_camera_counts_from_the_corner_of_the_crop() {
        let click = |x, y| InputEvent::Click {
            t: 1.0,
            pos: DVec2::new(x, y),
            button: vuoom_zoom::MouseButton::Left,
        };
        let events = [click(0.55, 0.5), InputEvent::KeyType { t: 2.0 }];
        assert!(matches!(camera_events(&events, None), Cow::Borrowed(_)));
        let right_half = CropRect {
            x: 0.5,
            w: 0.5,
            ..CropRect::full()
        };
        let inside = camera_events(&events, Some(right_half));
        let pos = inside[0].pos().unwrap();
        assert!((pos - DVec2::new(0.1, 0.5)).length() < 1e-9);
        assert_eq!(inside[1], events[1]);
    }

    #[test]
    fn choosing_a_crop_shows_the_whole_recording_with_its_masks_in_place() {
        let mut project = Project::new(SourceInfo {
            path: String::new(),
            width: 1000,
            height: 500,
            fps: 60.0,
            duration: 5.0,
        });
        let mask = HighlightBox {
            pixelate: false,
            id: 1,
            rect: Rect::new(0.6, 0.2, 0.1, 0.1),
            color: Color::BLACK,
            thickness: 0.0,
            filled: true,
            shape: HighlightShape::Mask,
            radius: 0.0,
            range: TimeRange::with_fade(0.0, 5.0, 0.0),
        };
        project.highlights.push(mask);
        project.highlights.push(HighlightBox {
            id: 2,
            shape: HighlightShape::Rect,
            ..mask
        });
        relayout(&mut project, |p| {
            p.crop = Some(CropRect {
                x: 0.5,
                w: 0.5,
                ..CropRect::full()
            });
            p.frame.padding = 0.1;
        });
        let (whole, _) = whole_picture(&project);
        assert_eq!(whole.output_dims(), (1000, 500));
        assert_eq!(whole.highlights.len(), 1);
        let rect = whole.highlights[0].rect;
        assert!((rect.x - 0.6).abs() < 1e-6 && (rect.w - 0.1).abs() < 1e-6);
        assert!(project.crop.is_some());
    }
    use vuoom_input::RawEventKind;

    #[test]
    fn late_cancel_and_early_return_only_remove_owned_exports() {
        let dir = test_dir("export");
        let out = dir.join("demo.mp4");
        let unrelated = dir.join("demo.part.mp4");
        std::fs::write(&out, b"original").unwrap();
        std::fs::write(&unrelated, b"other").unwrap();
        let part = ExportPart::reserve(&out).unwrap();
        let second = ExportPart::reserve(&out).unwrap();
        assert_ne!(part.0, second.0);
        assert_eq!(part.0.extension(), out.extension());
        assert!(part.0.exists());
        drop(second);
        assert_eq!(
            part.finish(&out, &AtomicBool::new(true)).unwrap_err(),
            "export cancelled"
        );
        assert_eq!(std::fs::read(&out).unwrap(), b"original");
        assert_eq!(std::fs::read(&unrelated).unwrap(), b"other");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_finished_export_is_kept_when_its_place_is_taken() {
        let dir = test_dir("export-taken");
        let out = dir.join("demo.mp4");
        let go = AtomicBool::new(false);
        let part = ExportPart::reserve(&out).unwrap();
        std::fs::write(&part.0, b"first").unwrap();
        assert_eq!(part.finish(&out, &go).unwrap(), out);

        // A folder can't be replaced by a file on any system, like a video that is open in a
        // player can't on Windows.
        std::fs::remove_file(&out).unwrap();
        std::fs::create_dir(&out).unwrap();
        std::fs::write(out.join("keep"), b"").unwrap();
        std::fs::write(dir.join("demo (2).mp4"), b"someone else's").unwrap();
        let part = ExportPart::reserve(&out).unwrap();
        std::fs::write(&part.0, b"second").unwrap();
        let kept = part.finish(&out, &go).unwrap();
        assert_eq!(kept, dir.join("demo (3).mp4"));
        assert_eq!(std::fs::read(&kept).unwrap(), b"second");
        assert_eq!(
            std::fs::read(dir.join("demo (2).mp4")).unwrap(),
            b"someone else's"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_the_hardware_encoders_own_failures_start_over() {
        let failed = blame_hardware(true, "encode frame 90: device lost".into());
        assert_eq!(
            failed.strip_prefix(HARDWARE_FAILED),
            Some("encode frame 90: device lost")
        );
        for (hardware, e) in [
            (false, "encode frame 90: device lost"),
            (true, "export cancelled"),
            (
                true,
                "finish: There is not enough space on the disk. (0x80070070)",
            ),
        ] {
            assert_eq!(blame_hardware(hardware, e.into()), e);
        }
    }

    #[test]
    fn stale_export_parts_are_told_from_the_users_files() {
        let dir = test_dir("export-stale");
        let old = std::time::SystemTime::now() - Duration::from_secs(3 * 24 * 60 * 60);
        let put = |name: &str, aged: bool| {
            let file = std::fs::File::create(dir.join(name)).unwrap();
            if aged {
                file.set_modified(old).unwrap();
            }
        };
        put(".vuoom-export-1a2b.mp4", true);
        put(".vuoom-export-ff00.gif", false);
        put(".vuoom-export-notes.mp4", true);
        put("demo.mp4", true);
        remove_stale_parts(&dir.join("new.mp4"));
        let mut left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                ".vuoom-export-ff00.gif",
                ".vuoom-export-notes.mp4",
                "demo.mp4"
            ]
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_quick_edits_of_one_kind_share_an_undo_step() {
        let mut edited = Edited {
            project: Some(Arc::new(test_project())),
            ..Edited::default()
        };
        let blur = |e: &mut Edited, on: bool| {
            e.edit("blur", |p| {
                p.motion_blur = on;
                Ok(())
            })
            .unwrap();
        };
        let was = edited.project.as_ref().unwrap().motion_blur;
        blur(&mut edited, !was);
        blur(&mut edited, was);
        assert_eq!(edited.undo.len(), 1, "one run");

        // The same kind of edit after a pause is a new one.
        edited.last_edit = Instant::now().checked_sub(MERGE_WITHIN);
        blur(&mut edited, !was);
        assert_eq!(edited.undo.len(), 2, "after a pause");

        // And so is one right after an undo, which has no run to join.
        edited.last_edit = None;
        blur(&mut edited, was);
        assert_eq!(edited.undo.len(), 3, "after an undo");
    }

    #[test]
    fn setting_what_is_set_is_no_edit() {
        let mut project = test_project();
        project.events.push(InputEvent::KeyType { t: 1.0 });
        let mut edited = Edited {
            project: Some(Arc::new(project)),
            redo: vec![test_project()],
            ..Edited::default()
        };
        edited.edit("", |_| Ok(())).unwrap();
        assert!(edited.undo.is_empty());
        assert_eq!(edited.redo.len(), 1, "Redo is still there");
        assert_eq!(edited.project.as_ref().unwrap().events.len(), 1);
    }

    #[test]
    fn a_late_mic_or_camera_open_loses_to_cancel() {
        let request = AtomicU64::new(1);
        assert!(current_request(&request, 1));
        request.fetch_add(1, Ordering::SeqCst);
        assert!(!current_request(&request, 1));
    }

    #[test]
    fn startup_failure_and_drain_notice_reach_the_panel() {
        assert_eq!(
            check_capture(vuoom_capture::Backend::Unavailable, || Some("gone".into())),
            Err("gone".into())
        );
        let mut calls = 0;
        let mut notice = Some(|_: &str| calls += 1);
        notify_trouble(&mut notice);
        notify_trouble(&mut notice);
        assert_eq!(calls, 1);
        assert_eq!(
            combine_warnings(Some("disk".into()), Some("join".into())).as_deref(),
            Some("disk\njoin")
        );
    }

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "vuoom-{name}-{}-{}",
            std::process::id(),
            unique_id()
        ));
        std::fs::create_dir(&dir).unwrap();
        dir
    }

    #[test]
    fn recovery_skips_a_torn_manifest_and_the_loaded_clip() {
        let root = tempfile::tempdir().unwrap();
        for id in ["1", "2", "3"] {
            let dir = root.path().join(id);
            let mut writer = FrameWriter::create(dir.clone()).unwrap();
            writer
                .push(CapturedFrame {
                    width: 2,
                    height: 2,
                    bgra: vec![0; 16],
                    qpc: 1,
                    dirty: None,
                })
                .unwrap();
            writer.finish().unwrap();
            save_manifest(&dir, &test_project()).unwrap();
        }
        let latest = root.path().join("3");
        std::fs::write(frame_store::project_path(&latest), "{").unwrap();
        let active = root.path().join("2");
        let (recovered, _, _) = recovery_from(root.path(), latest, Some(&active)).unwrap();
        assert_eq!(recovered, root.path().join("1"));
    }

    #[test]
    fn only_a_complete_join_releases_the_take() {
        let dir = test_dir("join");
        let take = dir.join("take");
        std::fs::create_dir(&take).unwrap();
        for scratch in frame_store::scratch_dirs() {
            assert!(temporary_store(&scratch));
        }
        assert!(temporary_store(&frame_store::sample_dir()));
        assert!(!temporary_store(&dir));
        frame_store::mark_kept(&dir);
        assert!(finish_join(&dir, &take, Err("full".into()), false).is_some());
        assert!(take.is_dir());
        assert!(!dir.join("kept").exists());
        frame_store::mark_kept(&dir);
        save_manifest(&dir, &test_project()).unwrap();
        save_manifest(&dir, &test_project()).unwrap();
        assert!(bundle::read_manifest(&dir).is_ok());
        assert!(finish_join(&dir, &take, Ok(()), false).is_none());
        assert!(!dir.join("kept").exists());
        assert!(!take.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn caption_job_rejects_a_reused_scratch_directory() {
        let job = CaptionJob {
            cancel: Arc::default(),
            dir: "scratch".into(),
            track: AudioTrack::new(AudioKind::Mic),
            rev: 1,
        };
        let mut edited = Edited {
            dir: Some(job.dir.clone()),
            clip_rev: 1,
            ..Edited::default()
        };
        assert!(job.check(&edited).is_ok());
        edited.clip_rev += 1;
        assert!(job.check(&edited).is_err());
    }

    #[test]
    fn trying_a_sample_never_writes_into_the_current_scratch_store() {
        for dir in frame_store::scratch_dirs() {
            assert_ne!(frame_store::free_scratch_dir(Some(&dir)), dir);
        }
    }

    #[test]
    fn legacy_frames_must_match_the_index_and_rgba_length() {
        let entry = FrameIndex {
            n: 0,
            w: 2,
            h: 2,
            t: 0.0,
        };
        assert!(entry.matches(&RgbaImage::new(2, 2, vec![0; 16])));
        assert!(!entry.matches(&RgbaImage::new(1, 2, vec![0; 8])));
        assert!(!entry.matches(&RgbaImage {
            width: 2,
            height: 2,
            pixels: vec![0; 12]
        }));
    }

    #[test]
    fn simulation_accepts_long_legacy_clips_but_rejects_extreme_metadata() {
        let mut source = test_project().source;
        source.duration = 24.0 * 3600.0;
        source.fps = 59.94;
        assert!(validate_source(&source).is_ok());
        source.fps = 1e8;
        assert!(validate_source(&source).is_err());
        source.fps = 60.0;
        source.duration = 1e12;
        assert!(validate_source(&source).is_err());
    }

    #[test]
    fn restoring_style_keeps_camera_but_zoom_rebuilds_it() {
        let mut edited = Edited {
            project: Some(Arc::new(test_project())),
            ..Edited::default()
        };
        resimulate(&mut edited);
        let track = edited.track.clone().unwrap();
        let mut next = test_project();
        next.show_clicks = !next.show_clicks;
        let mut previous = edited.restore_edits(next).unwrap();
        assert!(Arc::ptr_eq(&track, edited.track.as_ref().unwrap()));
        previous.zoom_config.amount += 0.1;
        edited.restore_edits(previous).unwrap();
        assert!(!Arc::ptr_eq(&track, edited.track.as_ref().unwrap()));
    }

    #[test]
    fn failed_edit_preserves_redo_and_does_not_push_undo() {
        let mut edited = Edited {
            project: Some(Arc::new(test_project())),
            redo: vec![test_project()],
            ..Edited::default()
        };
        let result: Result<(), String> = edited.edit("", |p| {
            p.zooms.get_mut(4).ok_or("no such zoom segment")?;
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(edited.redo.len(), 1);
        assert!(edited.undo.is_empty());
    }

    #[test]
    fn undo_keeps_one_input_log_and_the_same_json() {
        let mut project = test_project();
        project.events.push(InputEvent::KeyType { t: 1.0 });
        project.key_taps.push(KeyTap {
            t: 2.0,
            label: "Esc".into(),
        });
        let json = project.to_json().unwrap();
        let log = project.events.as_ptr();
        let mut edited = Edited {
            project: Some(Arc::new(project)),
            ..Edited::default()
        };
        snapshot(&mut edited, "");
        let (_, prev) = edited.undo.pop().unwrap();
        assert!(prev.events.is_empty() && prev.key_taps.is_empty());
        let current = Arc::make_mut(edited.project.as_mut().unwrap());
        current.show_keys = !current.show_keys;
        let redo = swap_edits(current, prev);
        assert!(redo.events.is_empty());
        assert_eq!(current.events.as_ptr(), log);
        assert_eq!(current.to_json().unwrap(), json);
    }

    #[test]
    fn clip_state_includes_crop_and_backing_matches_addition() {
        let mut project = test_project();
        project.crop = Some(CropRect {
            x: 0.25,
            w: 0.5,
            ..CropRect::full()
        });
        let edited = Edited {
            dir: Some("base".into()),
            project: Some(Arc::new(project.clone())),
            ..Edited::default()
        };
        assert_eq!(Session::clip_snapshot(&edited).unwrap().crop, project.crop);
        let (saved, dir) = edited.backing().unwrap();
        assert_eq!(saved.crop, project.crop);
        assert_eq!(dir, Path::new("base"));
        assert_eq!(edited.protected_dir(true), Some(Path::new("base")));
        assert_eq!(edited.protected_dir(false), None);
    }

    fn test_project() -> Project {
        Project::new(SourceInfo {
            path: String::new(),
            width: 800,
            height: 600,
            duration: 10.0,
            fps: 30.0,
        })
    }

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
    fn export_refuses_a_trim_entirely_inside_a_cut() {
        let mut project = test_project();
        project.cuts.push(Trim {
            start: 1.0,
            end: 5.0,
        });
        project.trim = Some(Trim {
            start: 2.0,
            end: 4.0,
        });
        let (_, span, speed, cuts) = out_mapping(&project);
        assert!(playable_frames(output_duration(span, &speed, &cuts), 30).is_err());
        assert_eq!(playable_frames(0.001, 30).unwrap(), 1);
    }

    #[test]
    fn looking_ahead_stops_at_a_cut_a_mask_and_the_trim() {
        let clock = Clock::new();
        let f = clock.freq();
        let at = |s: f64| rec((s * f as f64).round() as i64);
        let recs = [at(0.0), at(1.001), at(2.0), at(3.001), at(4.001)];
        let mut project = test_project();
        let pick = |p: &Project, t: f64| nearest_idx_paced(&recs, clock, 0, t, 30, p);
        // Nothing in the way: a frame a hair early is taken.
        assert_eq!(pick(&project, 1.0), Some(1));
        assert_eq!(pick(&project, 3.0), Some(3));
        project.cuts.push(Trim {
            start: 1.0005,
            end: 2.5,
        });
        project.highlights.push(HighlightBox {
            range: TimeRange::new(3.0005, 3.5),
            ..test_mask()
        });
        project.trim = Some(Trim {
            start: 0.0,
            end: 4.0005,
        });
        assert_eq!(pick(&project, 1.0), Some(0), "belongs to the cut");
        assert_eq!(pick(&project, 3.0), Some(2), "would show before its mask");
        assert_eq!(pick(&project, 4.0), Some(3), "past the trim");
        // The screen changed during the cut and stayed that way: that is what plays after it.
        assert_eq!(pick(&project, 2.5), Some(2));
        assert_eq!(pick(&project, 2.9), Some(2));
        // The mask is over, the picture under it is still there.
        assert_eq!(pick(&project, 3.7), Some(3));
        assert_eq!(nearest_idx_paced(&[], clock, 0, 1.0, 30, &project), None);
    }

    fn test_mask() -> HighlightBox {
        HighlightBox {
            id: 1,
            rect: Rect {
                x: 0.4,
                y: 0.4,
                w: 0.2,
                h: 0.2,
            },
            color: Color::BLACK,
            thickness: 0.0,
            filled: true,
            shape: HighlightShape::Mask,
            radius: 0.0,
            pixelate: false,
            range: TimeRange::new(3.0, 4.0),
        }
    }

    #[test]
    fn crop_preserves_source_pixels_with_and_without_padding() {
        for padding in [0.0, 0.1] {
            let mut project = test_project();
            project.frame.padding = padding;
            project.highlights.push(test_mask());
            relayout(&mut project, |p| {
                p.crop = Some(CropRect {
                    x: 0.25,
                    w: 0.5,
                    ..CropRect::full()
                });
            });
            let r = project.highlights[0].rect;
            assert!((r.x + r.w / 2.0 - 0.5).abs() < 0.002);
            assert!(r.w > 0.3);
            relayout(&mut project, |p| {
                p.crop = Some(CropRect {
                    x: 0.75,
                    w: 0.25,
                    ..CropRect::full()
                });
            });
            assert!(project.highlights[0].rect.x < 0.0);
            relayout(&mut project, |p| p.crop = None);
            let r = project.highlights[0].rect;
            assert!((r.x - 0.4).abs() < 1e-9 && (r.w - 0.2).abs() < 1e-9);
        }
    }

    #[test]
    fn a_mask_stays_put_when_the_frame_changes() {
        let mut project = test_project();
        project.highlights.push(test_mask());
        relayout(&mut project, |p| p.frame.padding = 0.1);
        // The picture shrank inside the frame, and the mask over its middle with it.
        let r = project.highlights[0].rect;
        assert!((r.x + r.w / 2.0 - 0.5).abs() < 1e-3);
        assert!(r.w < 0.2 && r.w > 0.1);
        relayout(&mut project, |p| p.frame.padding = 0.0);
        let r = project.highlights[0].rect;
        assert!((r.x - 0.4).abs() < 1e-9 && (r.w - 0.2).abs() < 1e-9);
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
    fn a_finalized_join_keeps_its_audio_epoch() {
        let mut project = test_project();
        let mut track = AudioTrack::new(AudioKind::System);
        track.offset = 6.0;
        project.audio.push(track);
        let recovered = Project::from_json(&project.to_json().unwrap()).unwrap();
        assert!(!is_placeholder(&recovered));
        assert_eq!(recovered.audio[0].offset, 6.0);
        project.source.duration = 0.0;
        assert!(is_placeholder(&project));
    }

    #[test]
    fn crash_recovery_keeps_closed_and_open_pauses_on_the_recording_clock() {
        let dir = test_dir("pauses");
        let clock = Clock::new();
        let f = clock.freq();
        let journal = PauseJournal::start(&dir, f).unwrap();
        for tick in [2 * f, 3 * f, 4 * f] {
            journal.record(tick).unwrap();
        }
        let (epoch, spans) = read_pauses(&dir).unwrap();
        assert_eq!(
            pauses_to_cuts(&spans, clock, epoch, 5.0),
            [
                Trim {
                    start: 1.0,
                    end: 2.0
                },
                Trim {
                    start: 3.0,
                    end: 5.0
                }
            ]
        );
        drop(journal);
        // The crash cut the last line off, or came before the first.
        std::fs::write(dir.join(PAUSE_FILE), "1\n20\n30\n4").unwrap();
        assert_eq!(read_pauses(&dir), Some((1, vec![(20, Some(30))])));
        std::fs::write(dir.join(PAUSE_FILE), "1").unwrap();
        assert_eq!(read_pauses(&dir), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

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
                     run: &dyn Fn(String) -> Result<String, String>| {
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
    fn a_quick_repeat_save_leaves_no_edits_to_recover() {
        let dir = test_dir("repeat-save");
        let to = dir.join("demo.vuoom");
        let born = || std::fs::metadata(to.join("frames/frames.raw"))?.created();
        let session = Session::new().unwrap();
        session.load_sample().unwrap();
        session.save_bundle(&to).unwrap();
        let first = born().unwrap();
        let marker = session.current_dir().unwrap().join("edited");

        session.set_trim(1.0, 8.0).unwrap();
        session.persist_edits().unwrap();
        assert!(marker.exists(), "backed up, not saved");
        session.save_bundle(&to).unwrap();
        assert_eq!(born().unwrap(), first, "only the manifest is written again");
        assert!(!marker.exists());
        // Nor does a backup that runs after the save bring them back.
        session.persist_edits().unwrap();
        assert!(!marker.exists());
        assert_eq!(bundle::read_manifest(&to).unwrap().trim.unwrap().end, 8.0);
        drop(session);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn preview_drags_belong_to_one_clip_even_with_equal_length_logs() {
        let track = simulate(&[], &[], 10.0, 60.0, &ZoomConfig::default());
        let preview = |events| {
            let mut project = test_project();
            project.cursor = Some(CursorStyle::default());
            project.events = events;
            let edited = Edited {
                project: Some(Arc::new(project)),
                ..Edited::default()
            };
            let project = edited.project.as_ref().unwrap();
            let drags = &edited.preview_drags;
            let scene = build_preview_scene(project, &track, 800, 600, 0.1, drags);
            assert!(drags.get().is_some());
            assert_eq!(
                scene,
                vuoom_render::build_scene(project, &track, 800, 600, 0.1)
            );
            scene.cursor.unwrap().x
        };
        // A 200 ms gap interpolates only while the button is held.
        let a = DVec2::new(0.2, 0.5);
        let b = DVec2::new(0.8, 0.5);
        let drag = preview(vec![
            InputEvent::DragStart { t: 0.0, pos: a },
            InputEvent::DragEnd { t: 0.2, pos: b },
        ]);
        let movement = preview(vec![
            InputEvent::Move { t: 0.0, pos: a },
            InputEvent::Move { t: 0.2, pos: b },
        ]);
        assert!(drag > movement);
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

        let drags = OnceLock::new();
        let scene_a = build_preview_scene(&project, &track, 1280, 720, 1.0, &drags);
        assert!(drags.get().is_none());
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
        let scene_b = build_preview_scene(&project, &track, 1280, 720, 1.0, &drags);
        assert!(key.matches(1, 1280, 720, 42, None, bg, None, None, &scene_b));
        // Changing dimensions, frame pixels_id, or clip_rev invalidates the preview cache.
        assert!(!key.matches(1, 1920, 1080, 42, None, bg, None, None, &scene_b));
        assert!(!key.matches(1, 1280, 720, 43, None, bg, None, None, &scene_b));
        assert!(!key.matches(2, 1280, 720, 42, None, bg, None, None, &scene_b));
        // Moving a GPU-owned hide mask invalidates the preview cache.
        project.highlights[1].rect.x = 0.6;
        let scene_c = build_preview_scene(&project, &track, 1280, 720, 1.0, &drags);
        assert!(!key.matches(1, 1280, 720, 42, None, bg, None, None, &scene_c));
    }
}
