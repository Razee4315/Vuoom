//! The `.vuoom` project model, the single, serializable source of truth for every
//! non-destructive edit.
//!
//! Rendering at any time `t` (scrubbing AND deterministic GIF export) reads this model;
//! nothing here touches the GPU or OS, so it is fully unit-testable. See
//! `docs/02-Architecture.md` and `docs/11-Editor-and-Annotations.md`.

mod annotation;
mod audio;
mod camera;
mod captions;
mod color;
mod cursor;
mod frame;
mod timeline;
mod timing;

pub use annotation::{
    ArrowAnnotation, ArrowStyle, HighlightBox, HighlightShape, StrokeAnnotation, TextAnnotation,
};
pub use audio::{AudioKind, AudioTrack};
pub use camera::{CameraOverlay, CameraShape, Corner};
pub use captions::{caption_at, Caption, CaptionPosition, CaptionStyle};
pub use color::{Color, Rect};
pub use cursor::{
    pointer_shape_at, ClickEffect, ClickStyle, CursorStyle, PointerImage, PointerLook,
    PointerShape, PointerShapeAt,
};
pub use frame::{AspectRatio, Background, FrameStyle, Shadow};
pub use timeline::{
    output_duration, output_segments, output_to_source, source_to_output, TimelineMap,
};
pub use timing::TimeRange;

// Re-export the zoom types so a Project is self-describing from one crate.
pub use vuoom_zoom::{InputEvent, ZoomConfig, ZoomKeyframe, ZoomStyle};

use serde::{Deserialize, Serialize};

/// Metadata about the captured intermediate the project edits.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceInfo {
    /// Path to the near-lossless captured intermediate.
    pub path: String,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    /// Recording duration in seconds.
    pub duration: f64,
}

/// Trim the clip to `[start, end]` (seconds).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Trim {
    pub start: f64,
    pub end: f64,
}

/// Play `[start, end]` at `factor`× speed (e.g. 4.0 to skim dead time).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SpeedRegion {
    pub start: f64,
    pub end: f64,
    pub factor: f64,
}

/// A labeled key press (e.g. `"Ctrl+Shift+P"`) for the optional keystroke overlay.
/// Only shortcuts and special keys are recorded, never plain typed text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeyTap {
    /// Press time in seconds from the start of the recording.
    pub t: f64,
    pub label: String,
}

/// The whole editable project.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Project {
    /// Manifest schema version (for forward migration).
    pub schema: u32,
    /// User-chosen project display title (persisted independently of the `.vuoom` folder name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub source: SourceInfo,
    /// The tunables used to plan zooms (so re-planning is reproducible).
    pub zoom_config: ZoomConfig,
    pub zooms: Vec<ZoomKeyframe>,
    /// The normalized input log, persisted so a reopened project can re-simulate the
    /// camera, panning needs the cursor samples, not just the zoom keyframes.
    #[serde(default)]
    pub events: Vec<InputEvent>,
    pub texts: Vec<TextAnnotation>,
    pub arrows: Vec<ArrowAnnotation>,
    pub highlights: Vec<HighlightBox>,
    /// Freehand pen strokes. Serde default keeps older projects loading.
    #[serde(default)]
    pub strokes: Vec<StrokeAnnotation>,
    pub trim: Option<Trim>,
    pub speed_regions: Vec<SpeedRegion>,
    /// Source-time ranges removed from the output entirely (mistakes, dead ends).
    #[serde(default)]
    pub cuts: Vec<Trim>,
    /// Render an expanding ripple at every recorded mouse click (preview + export).
    #[serde(default)]
    pub show_clicks: bool,
    /// How clicks are shown: the animation, its color, size and speed.
    #[serde(default)]
    pub click_style: ClickStyle,
    /// Shortcut/special key presses, captured at stop time for the keystroke overlay.
    #[serde(default)]
    pub key_taps: Vec<KeyTap>,
    /// Render the keystroke overlay (chips at the bottom of the frame).
    #[serde(default)]
    pub show_keys: bool,
    /// Optional normalized crop of the recorded frame (`None` = full frame). Applied
    /// before the zoom camera: the camera pans/zooms inside the cropped region, and the
    /// output aspect follows the crop. Serde default keeps older projects loading.
    #[serde(default)]
    pub crop: Option<CropRect>,
    pub frame: FrameStyle,
    pub aspect: AspectRatio,
    /// Recorded audio (microphone, system sound). Empty for silent takes and for projects
    /// saved before audio existed.
    #[serde(default)]
    pub audio: Vec<AudioTrack>,
    /// Whether the real pointer is baked into the recorded frames (true for every take
    /// made before the pointer could be hidden).
    #[serde(default = "yes")]
    pub pointer_captured: bool,
    /// Draw a clean, smoothed pointer from the input log (`None` = no re-drawn pointer).
    #[serde(default)]
    pub cursor: Option<CursorStyle>,
    /// Every change of the real pointer's shape during the take, in time order (arrow to
    /// text beam to hand...), so the re-drawn pointer changes with it. Empty for takes
    /// made before this was recorded: an arrow throughout.
    #[serde(default)]
    pub pointer_shapes: Vec<PointerShapeAt>,
    /// The height in pixels of the display the take was recorded on (0 = not known): the
    /// re-drawn pointer is sized to the screen, not to the part of it recorded.
    #[serde(default)]
    pub screen_height: u32,
    /// Blur the picture along the camera's movement during zooms and pans, like a real
    /// camera's shutter.
    #[serde(default = "yes")]
    pub motion_blur: bool,
    /// The webcam bubble, when the take recorded the camera.
    #[serde(default)]
    pub camera: Option<CameraOverlay>,
    /// Spoken words as timed captions (empty until the user generates them).
    #[serde(default)]
    pub captions: Vec<Caption>,
    #[serde(default)]
    pub caption_style: CaptionStyle,
}

fn yes() -> bool {
    true
}

/// A normalized crop rectangle in `0.0..=1.0` source space.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CropRect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl CropRect {
    /// The full-frame crop (no cropping).
    #[must_use]
    pub fn full() -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: 1.0,
        }
    }

    /// `true` when the crop covers (almost) the whole frame and is a no-op.
    #[must_use]
    pub fn is_full(&self) -> bool {
        self.x <= 1e-5 && self.y <= 1e-5 && self.w >= 1.0 - 1e-5 && self.h >= 1.0 - 1e-5
    }

    /// Clamp to a valid, non-degenerate crop inside the frame.
    #[must_use]
    pub fn sanitized(mut self) -> Option<Self> {
        const MIN: f64 = 0.05;
        self.w = self.w.clamp(MIN, 1.0);
        self.h = self.h.clamp(MIN, 1.0);
        self.x = self.x.clamp(0.0, 1.0 - self.w);
        self.y = self.y.clamp(0.0, 1.0 - self.h);
        if self.is_full() {
            None
        } else {
            Some(self)
        }
    }
}

impl Project {
    /// Current manifest schema version (2 added the persisted input-event log).
    pub const SCHEMA: u32 = 2;

    /// A fresh project for a freshly captured recording, with sensible defaults.
    #[must_use]
    pub fn new(source: SourceInfo) -> Self {
        Self {
            schema: Self::SCHEMA,
            display_name: None,
            source,
            zoom_config: ZoomConfig::default(),
            zooms: Vec::new(),
            events: Vec::new(),
            texts: Vec::new(),
            arrows: Vec::new(),
            highlights: Vec::new(),
            strokes: Vec::new(),
            trim: None,
            speed_regions: Vec::new(),
            cuts: Vec::new(),
            show_clicks: false,
            click_style: ClickStyle::default(),
            key_taps: Vec::new(),
            show_keys: false,
            crop: None,
            frame: FrameStyle::default(),
            aspect: AspectRatio::Original,
            audio: Vec::new(),
            pointer_captured: true,
            cursor: None,
            pointer_shapes: Vec::new(),
            screen_height: 0,
            motion_blur: true,
            camera: None,
            captions: Vec::new(),
            caption_style: CaptionStyle::default(),
        }
    }

    /// Source dimensions after the crop (the full frame when no crop is set).
    #[must_use]
    pub fn effective_source_dims(&self) -> (u32, u32) {
        match self.crop {
            None => (self.source.width.max(2), self.source.height.max(2)),
            Some(c) => {
                let w = ((f64::from(self.source.width) * c.w).round() as u32).max(2);
                let h = ((f64::from(self.source.height) * c.h).round() as u32).max(2);
                (w, h)
            }
        }
    }

    /// Output dimensions for the chosen aspect ratio, computed on the CROPPED source so
    /// the output aspect follows the crop, plus the frame's mat around it (see
    /// [`FrameStyle::framed_dims`]).
    #[must_use]
    pub fn output_dims(&self) -> (u32, u32) {
        let (sw, sh) = self.effective_source_dims();
        let (w, h) = self.aspect.output_dims(sw, sh);
        self.frame.framed_dims(w, h)
    }

    /// The effective time window after trimming.
    #[must_use]
    pub fn active_range(&self) -> (f64, f64) {
        match self.trim {
            Some(t) => (t.start, t.end),
            None => (0.0, self.source.duration),
        }
    }

    /// Add `take` to the end of this project: one timeline, with the take's input log,
    /// zooms, pauses and pointer moved to where it now plays. The look of the project stays
    /// (frame, annotations, pointer style), and so does any trim, unless it ran to the old
    /// end, when it runs to the new one. Audio is the caller's: it lives in files.
    pub fn append(&mut self, take: &Project) {
        let at = self.source.duration;
        self.events
            .extend(take.events.iter().map(|e| e.shifted(at)));
        self.zooms.extend(take.zooms.iter().map(|z| ZoomKeyframe {
            start: z.start + at,
            end: z.end + at,
            ..*z
        }));
        self.key_taps.extend(take.key_taps.iter().map(|k| KeyTap {
            t: k.t + at,
            label: k.label.clone(),
        }));
        self.pointer_shapes.extend(
            take.pointer_shapes
                .iter()
                .map(|p| PointerShapeAt { t: p.t + at, ..*p }),
        );
        self.cuts.extend(take.cuts.iter().map(|c| Trim {
            start: c.start + at,
            end: c.end + at,
        }));
        self.source.duration = at + take.source.duration;
        self.source.fps = self.source.fps.max(take.source.fps);
        if let Some(trim) = self.trim.as_mut().filter(|t| t.end >= at - 1e-6) {
            trim.end = self.source.duration;
        }
    }

    /// Serialize to a pretty `.vuoom` JSON manifest.
    ///
    /// # Errors
    /// Returns a [`serde_json::Error`] if serialization fails.
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    /// Parse a `.vuoom` JSON manifest, migrating older schemas forward first.
    ///
    /// The document is read untyped, its `schema` is inspected (absent means the
    /// pre-schema-field v1 layout), [`migrate`] advances it one version at a time up
    /// to [`Self::SCHEMA`], and only then is it deserialized into a typed [`Project`].
    /// This gives every future schema bump a concrete place to transform old JSON
    /// instead of relying solely on `#[serde(default)]`.
    ///
    /// # Errors
    /// Returns a [`serde_json::Error`] if the JSON is malformed or mistyped, or if the
    /// manifest was written by a *newer* Vuoom (schema greater than [`Self::SCHEMA`]),
    /// which this build cannot safely interpret.
    pub fn from_json(s: &str) -> Result<Self, serde_json::Error> {
        use serde::de::Error as _;

        let mut value: serde_json::Value = serde_json::from_str(s)?;

        // Bundles predating the `schema` field are v1 by definition. One that holds anything
        // but a version number is damaged, not old.
        let schema = match value.get("schema") {
            None => 1,
            Some(v) => v
                .as_u64()
                .filter(|&v| v > 0)
                .ok_or_else(|| serde_json::Error::custom("its version number is invalid"))?,
        };

        // A newer bundle may have renamed or retyped fields this build has never
        // seen; deserializing it would silently drop or mangle data, so refuse.
        if schema > u64::from(Self::SCHEMA) {
            return Err(serde_json::Error::custom(format!(
                "this project was saved by a newer Vuoom (schema {schema}, this build \
                 understands up to schema {}); please update Vuoom to open it",
                Self::SCHEMA
            )));
        }

        // Advance the raw document one version at a time until it matches SCHEMA.
        for from in schema as u32..Self::SCHEMA {
            migrate(from, &mut value);
        }

        // Whatever the document claimed, the typed struct carries the current version.
        if let Some(obj) = value.as_object_mut() {
            obj.insert("schema".into(), serde_json::Value::from(Self::SCHEMA));
        }

        serde_json::from_value(value)
    }
}

/// Transform a raw `.vuoom` document in place from schema `from` to schema `from + 1`.
///
/// [`Project::from_json`] calls this sequentially (`from`, `from + 1`, …) until the
/// document reaches [`Project::SCHEMA`], so each arm only has to advance a single
/// version. This is the hook the next schema bump plugs into: when a field is renamed,
/// retyped, or split, add the matching arm here to rewrite the JSON so the typed
/// deserialization that follows still succeeds on old bundles.
///
/// # Migration steps
/// - `1 => 2`: schema 2 added the persisted `events` log alongside `cuts`,
///   `show_clicks`, `key_taps`, and `show_keys`. Every one of those is
///   `#[serde(default)]`, so a v1 document deserializes unchanged, this step is an
///   intentional no-op, kept to document the transition and anchor the loop above.
fn migrate(from: u32, value: &mut serde_json::Value) {
    // 1 -> 2: purely additive, all new fields covered by serde defaults, no
    // transform needed. When a step does need one, match on `from` here and
    // rewrite `value`; the typed deserialization in `from_json` remains the
    // final gate on validity.
    let _ = (from, value);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_invalid_version_is_refused_not_guessed() {
        let with = |schema: serde_json::Value| {
            let json = Project::new(sample_source()).to_json().unwrap();
            let mut doc: serde_json::Value = serde_json::from_str(&json).unwrap();
            doc["schema"] = schema;
            Project::from_json(&doc.to_string())
        };
        assert!(with(1.into()).is_ok());
        // 2^32 + 2 must not wrap around to 2.
        for bad in [
            0.into(),
            (-1).into(),
            1.5.into(),
            "2".into(),
            4_294_967_298_u64.into(),
        ] {
            assert!(with(bad).is_err());
        }
    }

    #[test]
    fn a_take_joins_the_end_of_the_timeline() {
        let mut a = Project::new(sample_source());
        let start = a.source.duration;
        a.trim = Some(Trim {
            start: 1.0,
            end: start,
        });
        let mut take = Project::new(SourceInfo {
            duration: 4.0,
            ..sample_source()
        });
        take.events.push(InputEvent::KeyType { t: 1.5 });
        take.cuts.push(Trim {
            start: 1.0,
            end: 2.0,
        });
        take.key_taps.push(KeyTap {
            t: 0.5,
            label: "Ctrl+S".into(),
        });
        a.append(&take);
        assert_eq!(a.source.duration, start + 4.0);
        assert_eq!(a.events[0].t(), start + 1.5);
        assert_eq!(a.cuts[0].start, start + 1.0);
        assert_eq!(a.key_taps[0].t, start + 0.5);
        // A trim that ran to the old end runs to the new one.
        assert_eq!(a.trim.unwrap().end, start + 4.0);
    }

    fn sample_source() -> SourceInfo {
        SourceInfo {
            path: "capture.mkv".into(),
            width: 2560,
            height: 1440,
            fps: 60.0,
            duration: 12.0,
        }
    }

    #[test]
    fn new_project_has_defaults() {
        let p = Project::new(sample_source());
        assert_eq!(p.schema, Project::SCHEMA);
        assert!(p.zooms.is_empty());
        assert_eq!(p.aspect, AspectRatio::Original);
        assert_eq!(p.active_range(), (0.0, 12.0));
    }

    #[test]
    fn json_round_trip_is_lossless() {
        let mut p = Project::new(sample_source());
        p.texts.push(TextAnnotation {
            badge: false,
            id: 1,
            text: "Hello, README!".into(),
            pos: glam::DVec2::new(0.1, 0.1),
            font_size: 0.05,
            color: Color::WHITE,
            bold: true,
            italic: false,
            background: false,
            font: String::new(),
            range: TimeRange::with_fade(1.0, 4.0, 0.3),
        });
        p.aspect = AspectRatio::Widescreen;

        let json = p.to_json().expect("serialize");
        let back = Project::from_json(&json).expect("deserialize");
        assert_eq!(p, back);
    }

    #[test]
    fn legacy_v1_bundle_migrates_and_round_trips() {
        // Simulate a schema-1 bundle: strip the `schema` tag (v1 predates the field)
        // and every field schema 2 introduced, leaving only the original v1 shape.
        let p = Project::new(sample_source());
        let mut v: serde_json::Value = serde_json::from_str(&p.to_json().unwrap()).unwrap();
        let obj = v.as_object_mut().unwrap();
        obj.remove("schema");
        obj.remove("events");
        obj.remove("cuts");
        obj.remove("show_clicks");
        obj.remove("key_taps");
        obj.remove("show_keys");
        let legacy = serde_json::to_string(&v).unwrap();

        let back = Project::from_json(&legacy).expect("v1 bundle should migrate + parse");
        // Migration stamps the current schema; serde defaults fill the new fields.
        assert_eq!(back.schema, Project::SCHEMA);
        assert!(back.events.is_empty());
        assert!(back.cuts.is_empty());
        assert!(!back.show_clicks);
        assert!(back.key_taps.is_empty());
        assert!(!back.show_keys);
        assert_eq!(back, p);
    }

    #[test]
    fn newer_schema_is_rejected() {
        let p = Project::new(sample_source());
        let mut v: serde_json::Value = serde_json::from_str(&p.to_json().unwrap()).unwrap();
        v.as_object_mut()
            .unwrap()
            .insert("schema".into(), serde_json::Value::from(99));
        let doc = serde_json::to_string(&v).unwrap();

        let err = Project::from_json(&doc).expect_err("a newer schema must be rejected");
        assert!(
            err.to_string().contains("newer Vuoom"),
            "unexpected error message: {err}"
        );
    }

    #[test]
    fn widescreen_output_dims_are_even_and_16_9() {
        let p = Project {
            aspect: AspectRatio::Widescreen,
            ..Project::new(sample_source())
        };
        let (w, h) = p.output_dims();
        assert_eq!(w % 2, 0);
        assert_eq!(h % 2, 0);
        // 1440 * 16/9 = 2560
        assert_eq!((w, h), (2560, 1440));
    }

    #[test]
    fn a_frame_grows_the_output_around_the_recording() {
        let mut p = Project::new(SourceInfo {
            width: 1920,
            height: 1080,
            ..sample_source()
        });
        assert_eq!(p.output_dims(), (1920, 1080));
        p.frame.padding = 0.04;
        let (w, h) = p.output_dims();
        // The recording keeps its 1920x1080 pixels; the mat is added around them.
        assert_eq!((w, h), (2086, 1174));
        assert_eq!((w % 2, h % 2), (0, 0));
        // And the output keeps the recording's shape (to within the rounding of a pixel).
        let drift = f64::from(w) / f64::from(h) - 16.0 / 9.0;
        assert!(drift.abs() < 2e-3, "aspect drifted by {drift}");
        // Too big for a GPU texture: the output stays the recording's size.
        p.source.width = 7680;
        p.source.height = 4320;
        p.frame.padding = 0.075;
        assert_eq!(p.output_dims(), (7680, 4320));
    }
}
