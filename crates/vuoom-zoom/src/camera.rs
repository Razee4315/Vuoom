//! The virtual camera: critically-damped springs + an off-screen clamp, simulated over
//! the whole clip into a per-frame track that scrubbing and export both read.
//!
//! Math and defaults: `docs/04-Input-and-AutoZoom.md`. Pure logic, fully unit-tested.

use crate::config::ZoomConfig;
use crate::event::InputEvent;
use crate::keyframe::{ZoomKeyframe, ZoomMode, ZoomStyle};
use glam::DVec2;
use serde::{Deserialize, Serialize};
use std::f64::consts::LN_2;

/// Camera pose for one frame: normalized `center` and `zoom` multiplier.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CameraState {
    pub center: DVec2,
    pub zoom: f64,
}

impl Default for CameraState {
    fn default() -> Self {
        Self {
            center: DVec2::splat(0.5),
            zoom: 1.0,
        }
    }
}

/// Critically-damped spring, exact integration, frame-rate independent, no overshoot.
///
/// `hl` is the half-life in seconds (time to close half the remaining distance).
pub fn spring_update(x: &mut f64, v: &mut f64, goal: f64, hl: f64, dt: f64) {
    // Guard against a zero/negative half-life: it would make `y` infinite and poison the
    // whole track with NaN (every `hl_*` is user-editable in the inspector).
    let hl = hl.max(1e-4);
    // Critical damping derived from the half-life: y = 2*ln2 / hl.
    let y = 2.0 * LN_2 / hl;
    let j0 = *x - goal;
    let j1 = *v + j0 * y;
    let eydt = (-y * dt).exp();
    *x = eydt * (j0 + j1 * dt) + goal;
    *v = eydt * (*v - j1 * y * dt);
    if (*x - goal).abs() < 1e-6 && v.abs() < 1e-5 {
        *x = goal;
        *v = 0.0;
    }
}

fn spring_vec(x: &mut DVec2, v: &mut DVec2, goal: DVec2, hl: f64, dt: f64) {
    spring_update(&mut x.x, &mut v.x, goal.x, hl, dt);
    spring_update(&mut x.y, &mut v.y, goal.y, hl, dt);
}

/// Clamp the camera center so the zoomed viewport never reveals area outside the frame.
#[must_use]
pub fn clamp_camera(center: DVec2, zoom: f64) -> DVec2 {
    let half = 0.5 / zoom.max(1.0);
    DVec2::new(
        center.x.clamp(half, 1.0 - half),
        center.y.clamp(half, 1.0 - half),
    )
}

/// Bias a focus point toward a screen edge when the cursor is near it, so corner
/// content is not cropped once the camera clamp kicks in.
fn snap_to_edges(p: DVec2, ratio: f64) -> DVec2 {
    DVec2::new(snap_axis(p.x, ratio), snap_axis(p.y, ratio))
}

fn snap_axis(v: f64, ratio: f64) -> f64 {
    if ratio <= 0.0 {
        v
    } else if v < ratio {
        // C2-smooth quintic remap: p(0)=0, p'(0)=0, p''(0)=0, p(1)=1, p'(1)=1, p''(1)=0.
        // Strictly monotonic and biases near-edge cursors toward 0 without any slope kink.
        let u = (v / ratio).clamp(0.0, 1.0);
        ratio * u * u * u * (6.0 - 8.0 * u + 3.0 * u * u)
    } else if v > 1.0 - ratio {
        let u = ((1.0 - v) / ratio).clamp(0.0, 1.0);
        1.0 - ratio * u * u * u * (6.0 - 8.0 * u + 3.0 * u * u)
    } else {
        v
    }
}

/// What the camera should aim for on a single frame, before smoothing and clamping.
///
/// This is the one place the offline planner (keyframe-driven) and the live preview
/// (hotkey-toggle-driven) differ, they resolve *what* to look at from different inputs,
/// then hand it to the same [`CameraFilter::step`] so the motion stays identical.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CameraTarget {
    /// No active zoom: settle back to the centered, unzoomed pose.
    Idle,
    /// Auto-follow: zoom to `amount`, focus the edge-snapped smoothed cursor.
    Auto { amount: f64, edge_snap_ratio: f64 },
    /// Manual: zoom to `amount`, hold a fixed normalized focus point.
    Manual { amount: f64, focus: DVec2 },
}

/// The online spring state behind the camera: pre-smooth, zoom, and pan springs plus the
/// jitter dead-zone. Shared verbatim by the offline [`simulate`] and the live preview so
/// the two can never drift out of lock-step. Call [`CameraFilter::step`] once per frame.
#[derive(Debug, Clone, Copy)]
pub struct CameraFilter {
    smoothed: DVec2,
    smoothed_v: DVec2,
    center: DVec2,
    center_v: DVec2,
    pan_target: DVec2,
    /// Log-scale zoom (`ln(zoom)`) for perceptually uniform zoom-in/out acceleration.
    log_zoom: f64,
    log_zoom_v: f64,
}

impl CameraFilter {
    /// Start from a resting camera (centered, unzoomed) with the pre-smoother primed to
    /// `cursor` so the first frame does not spring in from an arbitrary point.
    #[must_use]
    pub fn new(cursor: DVec2) -> Self {
        Self {
            smoothed: cursor,
            smoothed_v: DVec2::ZERO,
            center: DVec2::splat(0.5),
            center_v: DVec2::ZERO,
            pan_target: DVec2::splat(0.5),
            log_zoom: 0.0,
            log_zoom_v: 0.0,
        }
    }

    /// Advance the camera by `dt` seconds toward `target`, feeding in the latest raw cursor.
    ///
    /// Pre-smooths the cursor, resolves the target zoom/focus (with C2 edge-snap and a
    /// circular soft-leash jitter dead-zone), integrates perceptual log-zoom and pan springs
    /// without edge-clamp velocity wind-up, and clamps the viewport on-screen.
    pub fn step(
        &mut self,
        raw_cursor: DVec2,
        target: CameraTarget,
        cfg: &ZoomConfig,
        dt: f64,
    ) -> CameraState {
        // Pre-smooth the raw cursor ("shaky -> glide").
        spring_vec(
            &mut self.smoothed,
            &mut self.smoothed_v,
            raw_cursor,
            cfg.hl_cursor,
            dt,
        );

        let (target_zoom, focus, use_dead_zone) = match target {
            CameraTarget::Idle => (1.0, DVec2::splat(0.5), false),
            CameraTarget::Auto {
                amount,
                edge_snap_ratio,
            } => (
                amount.max(1.0),
                snap_to_edges(self.smoothed, edge_snap_ratio),
                true,
            ),
            CameraTarget::Manual { amount, focus } => (amount.max(1.0), focus, false),
        };

        // Circular soft-leash dead-zone: eliminates stop-start ratcheting while still
        // filtering cursor micro-jitter in Auto mode. Bypassed when Idle (re-center) or
        // Manual (so user-chosen coordinates land exactly).
        if !use_dead_zone || cfg.dead_zone <= 0.0 {
            self.pan_target = focus;
        } else {
            let d = focus - self.pan_target;
            let len = d.length();
            if len > cfg.dead_zone {
                self.pan_target = focus - d * (cfg.dead_zone / len);
            }
        }

        // Perceptual log-zoom spring: zoom-out a touch faster than zoom-in.
        let target_log = target_zoom.ln();
        let zooming_out = target_log < self.log_zoom;
        let zoom_hl = if zooming_out {
            cfg.hl_zoom * 0.85
        } else {
            cfg.hl_zoom
        };
        spring_update(
            &mut self.log_zoom,
            &mut self.log_zoom_v,
            target_log,
            zoom_hl,
            dt,
        );
        let zoom = self.log_zoom.exp().max(1.0);

        // Harmonize pan and zoom coupling:
        // - Clamp `legal_goal` to the current `zoom` so zooming into a screen corner glides
        //   inside the opening viewport instead of slamming into the clamp rail and shedding
        //   velocity every frame.
        // - During zoom-out, keep pan half-life at least as responsive as `zoom_hl` so
        //   re-centering never gets overtaken by the shrinking viewport clamp.
        let legal_goal = clamp_camera(self.pan_target, zoom);
        let pan_hl = if zooming_out {
            cfg.hl_pan.min(zoom_hl)
        } else {
            cfg.hl_pan
        };
        spring_vec(&mut self.center, &mut self.center_v, legal_goal, pan_hl, dt);

        // Clamp camera center and shed outward velocity whenever an edge stops motion.
        let half = 0.5 / zoom;
        let hi = 1.0 - half;
        if self.center.x <= half {
            self.center.x = half;
            self.center_v.x = self.center_v.x.max(0.0);
        } else if self.center.x >= hi {
            self.center.x = hi;
            self.center_v.x = self.center_v.x.min(0.0);
        }
        if self.center.y <= half {
            self.center.y = half;
            self.center_v.y = self.center_v.y.max(0.0);
        } else if self.center.y >= hi {
            self.center.y = hi;
            self.center_v.y = self.center_v.y.min(0.0);
        }

        CameraState {
            center: self.center,
            zoom,
        }
    }
}

/// A precomputed per-frame camera path. Deterministic: the same inputs always produce
/// the same track, so scrubbing and GIF export share one source of truth.
#[derive(Debug, Clone)]
pub struct CameraTrack {
    fps: f64,
    frames: Vec<CameraState>,
}

impl CameraTrack {
    /// Frames per second this track was simulated at.
    #[must_use]
    pub fn fps(&self) -> f64 {
        self.fps
    }

    /// The raw per-frame states.
    #[must_use]
    pub fn frames(&self) -> &[CameraState] {
        &self.frames
    }

    /// Camera pose at an arbitrary time `t` (seconds), linearly interpolated.
    #[must_use]
    pub fn at(&self, t: f64) -> CameraState {
        if self.frames.is_empty() {
            return CameraState::default();
        }
        let last = self.frames.len() - 1;
        let f = (t * self.fps).clamp(0.0, last as f64);
        let i = f.floor() as usize;
        let frac = f - i as f64;
        if i < last {
            let a = self.frames[i];
            let b = self.frames[i + 1];
            let zoom = if (a.zoom - b.zoom).abs() <= 1e-12 {
                a.zoom
            } else {
                let la = a.zoom.max(1.0).ln();
                let lb = b.zoom.max(1.0).ln();
                (la + (lb - la) * frac).exp()
            };
            CameraState {
                center: a.center.lerp(b.center, frac),
                zoom,
            }
        } else {
            self.frames[last]
        }
    }
}

/// Simulate the camera over the whole clip, producing a [`CameraTrack`].
///
/// Per frame: pre-smooth the linearly interpolated raw cursor, pick the active segment's
/// target zoom and focus (with C2 edge-snap and soft-leash dead-zone), integrate the
/// perceptual log-zoom and pan springs at >= 60 Hz, and clamp.
#[must_use]
pub fn simulate(
    events: &[InputEvent],
    keyframes: &[ZoomKeyframe],
    duration: f64,
    fps: f64,
    cfg: &ZoomConfig,
) -> CameraTrack {
    // Always simulate at least 60 Hz so sparse or low-FPS screen recordings still produce
    // silky-smooth camera curves without C0 step kinks during 60 fps playback/export.
    let fps = fps.max(60.0);
    let frame_count = (duration * fps).ceil().max(1.0) as usize + 1;
    let dt = 1.0 / fps;

    // Raw cursor samples (anything with a position), in time order.
    let mut samples: Vec<(f64, DVec2)> = events
        .iter()
        .filter_map(|e| e.pos().map(|p| (e.t(), p)))
        .collect();
    samples.sort_by(|a, b| a.0.total_cmp(&b.0));

    let first_cursor = samples.first().map_or(DVec2::splat(0.5), |s| s.1);
    let mut cam = CameraFilter::new(first_cursor);

    // Advancing O(F + K) keyframe cursor (zero allocation when already sorted by start).
    let sorted_kfs: Vec<ZoomKeyframe>;
    let kfs: &[ZoomKeyframe] = if keyframes.windows(2).all(|w| w[0].start <= w[1].start) {
        keyframes
    } else {
        sorted_kfs = {
            let mut v = keyframes.to_vec();
            v.sort_by(|a, b| a.start.total_cmp(&b.start));
            v
        };
        &sorted_kfs
    };

    let mut si = 0;
    let mut ki = 0;
    let mut active_style = ZoomStyle::Smooth;
    let mut frames = Vec::with_capacity(frame_count);
    for i in 0..frame_count {
        let t = i as f64 * dt;

        // Advance past samples at or before `t` and linearly interpolate across active motion
        // (< 60 ms gaps) to avoid 125 Hz mouse vs 60 fps beat-frequency jitter.
        while si < samples.len() && samples[si].0 <= t {
            si += 1;
        }
        let raw_cursor = match (
            si.checked_sub(1).and_then(|j| samples.get(j)),
            samples.get(si),
        ) {
            (Some(&(ta, a)), Some(&(tb, b))) => {
                let span = tb - ta;
                if span > 1e-9 && span <= 0.06 {
                    a.lerp(b, ((t - ta) / span).clamp(0.0, 1.0))
                } else {
                    a
                }
            }
            (Some(&(_, a)), None) => a,
            (None, Some(&(_, b))) => b,
            (None, None) => DVec2::splat(0.5),
        };

        // Advance past finished keyframes in O(F + K) total time. Carry the exiting
        // keyframe's `ZoomStyle` through zoom-out so Snappy/Slow segments release with
        // the same feel they entered with.
        while ki < kfs.len() && kfs[ki].end <= t {
            ki += 1;
        }
        let (target, hl_mul) = match kfs.get(ki).filter(|k| k.contains(t)) {
            Some(k) => {
                active_style = k.style;
                let target = match k.mode {
                    ZoomMode::Auto => CameraTarget::Auto {
                        amount: k.amount,
                        edge_snap_ratio: k.edge_snap_ratio,
                    },
                    ZoomMode::Manual { pos } => CameraTarget::Manual {
                        amount: k.amount,
                        focus: pos,
                    },
                };
                (target, k.style.half_life_mul())
            }
            None => (CameraTarget::Idle, active_style.half_life_mul()),
        };
        // Scale the zoom & pan half-lives for this segment's feel. `Smooth` yields a
        // multiplier of exactly 1.0, so `* 1.0` leaves the values (and output) unchanged.
        let mut frame_cfg = *cfg;
        frame_cfg.hl_zoom *= hl_mul;
        frame_cfg.hl_pan *= hl_mul;
        frames.push(cam.step(raw_cursor, target, &frame_cfg, dt));
    }

    CameraTrack { fps, frames }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spring_settles_toward_goal() {
        let (mut x, mut v) = (0.0, 0.0);
        for _ in 0..240 {
            spring_update(&mut x, &mut v, 1.0, 0.25, 1.0 / 60.0);
        }
        assert!((x - 1.0).abs() < 1e-3, "spring did not settle: x={x}");
    }

    #[test]
    fn spring_never_overshoots() {
        let (mut x, mut v) = (0.0, 0.0);
        let mut max = 0.0_f64;
        for _ in 0..600 {
            spring_update(&mut x, &mut v, 1.0, 0.25, 1.0 / 120.0);
            max = max.max(x);
        }
        assert!(
            max <= 1.0 + 1e-6,
            "critically-damped spring overshot to {max}"
        );
    }

    #[test]
    fn clamp_keeps_viewport_in_bounds() {
        let c = clamp_camera(DVec2::new(0.0, 1.0), 2.0);
        assert_eq!(c, DVec2::new(0.25, 0.75));
        // At zoom 1.0 the only valid center is the middle.
        assert_eq!(clamp_camera(DVec2::new(0.0, 0.0), 1.0), DVec2::splat(0.5));
    }

    #[test]
    fn spring_zero_half_life_does_not_nan() {
        // hl=0 used to make `y` infinite -> NaN; the guard must keep it finite.
        let (mut x, mut v) = (0.0, 0.0);
        spring_update(&mut x, &mut v, 1.0, 0.0, 1.0 / 60.0);
        assert!(x.is_finite() && v.is_finite(), "x={x} v={v}");
    }

    #[test]
    fn zoom_style_changes_settle_speed() {
        use crate::keyframe::{ZoomKeyframe, ZoomMode, ZoomStyle};
        let cfg = ZoomConfig::default();
        let seg = |style| ZoomKeyframe {
            start: 0.0,
            end: 6.0,
            amount: 2.0,
            mode: ZoomMode::Auto,
            edge_snap_ratio: 0.0,
            style,
        };
        // How far the zoom has risen shortly after the segment starts: a shorter
        // half-life closes the gap faster, so snappy leads smooth leads slow.
        let sample = |style| simulate(&[], &[seg(style)], 6.0, 60.0, &cfg).at(0.4).zoom;
        let snappy = sample(ZoomStyle::Snappy);
        let smooth = sample(ZoomStyle::Smooth);
        let slow = sample(ZoomStyle::Slow);
        assert!(
            snappy > smooth,
            "snappy {snappy} should lead smooth {smooth}"
        );
        assert!(smooth > slow, "smooth {smooth} should lead slow {slow}");
    }

    #[test]
    fn simulate_zero_fps_produces_finite_track() {
        // fps=0 used to make `dt` infinite -> a NaN-poisoned track.
        let track = simulate(&[], &[], 1.0, 0.0, &ZoomConfig::default());
        assert!(!track.frames().is_empty());
        assert!(track
            .frames()
            .iter()
            .all(|f| f.zoom.is_finite() && f.center.x.is_finite() && f.center.y.is_finite()));
    }

    #[test]
    fn manual_target_bypasses_dead_zone_and_lands_exactly() {
        let cfg = ZoomConfig {
            dead_zone: 0.15,
            ..ZoomConfig::default()
        };
        // Focus is inside `dead_zone` from center (0.5, 0.5): Manual must still move to it.
        let focus = DVec2::new(0.56, 0.54);
        let kf = ZoomKeyframe {
            start: 0.0,
            end: 6.0,
            amount: 2.0,
            mode: ZoomMode::Manual { pos: focus },
            edge_snap_ratio: 0.0,
            style: ZoomStyle::Snappy,
        };
        let track = simulate(&[], &[kf], 6.0, 60.0, &cfg);
        let settled = track.at(5.5);
        assert!(
            (settled.center.x - focus.x).abs() < 1e-5 && (settled.center.y - focus.y).abs() < 1e-5,
            "manual focus drifted: {:?} vs {:?}",
            settled.center,
            focus
        );
    }

    #[test]
    fn spring_snaps_exactly_and_zoom_out_carries_exiting_style() {
        let (mut x, mut v) = (0.0, 0.0);
        for _ in 0..600 {
            spring_update(&mut x, &mut v, 1.0, 0.15, 1.0 / 60.0);
        }
        assert_eq!(x, 1.0);
        assert_eq!(v, 0.0);

        let cfg = ZoomConfig::default();
        let seg = |style| ZoomKeyframe {
            start: 0.0,
            end: 3.0,
            amount: 2.0,
            mode: ZoomMode::Manual {
                pos: DVec2::splat(0.5),
            },
            edge_snap_ratio: 0.0,
            style,
        };
        // 0.35s after keyframe end: Snappy releases faster than Smooth, which releases faster than Slow.
        let out_zoom = |style| simulate(&[], &[seg(style)], 6.0, 60.0, &cfg).at(3.35).zoom;
        let snappy = out_zoom(ZoomStyle::Snappy);
        let smooth = out_zoom(ZoomStyle::Smooth);
        let slow = out_zoom(ZoomStyle::Slow);
        assert!(
            snappy < smooth,
            "snappy zoom-out {snappy} should settle faster than smooth {smooth}"
        );
        assert!(
            smooth < slow,
            "smooth zoom-out {smooth} should settle faster than slow {slow}"
        );
    }
}
