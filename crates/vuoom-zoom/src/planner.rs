//! The auto-zoom planner: turns a timestamped input log into editable zoom segments.
//!
//! Click-driven, debounced, hold-extended, and frequency-limited, the algorithm from
//! `docs/04-Input-and-AutoZoom.md` Part B. Pure logic, no GPU/OS, fully unit-tested.
//!
//! Input events are assumed chronological (a capture log always is).

use crate::config::ZoomConfig;
use crate::event::InputEvent;
use crate::keyframe::{ZoomKeyframe, ZoomMode, ZoomStyle};
use glam::DVec2;

/// A growing cluster of nearby-in-time-and-space zoom triggers.
struct Cluster {
    first_t: f64,
    last_t: f64,
    sum: DVec2,
    count: u32,
}

impl Cluster {
    fn centroid(&self) -> DVec2 {
        self.sum / f64::from(self.count)
    }
}

/// Plan zoom segments from an input event log over a clip of `duration` seconds.
///
/// Returns editable [`ZoomKeyframe`]s in start order. An empty log (or one with no
/// clicks/drags) yields no zooms, the clip stays at 1.0.
///
/// The manual hotkey (Ctrl+Shift+Z) is an explicit **toggle**: the first press zooms in
/// (and the camera follows the cursor), the next press zooms back out, and so on, so you
/// control exactly when a product demo is zoomed. Click-to-zoom (opt-in) keeps the
/// debounced auto-clustering instead.
#[must_use]
pub fn plan_zooms(events: &[InputEvent], duration: f64, cfg: &ZoomConfig) -> Vec<ZoomKeyframe> {
    let mut segments = manual_toggle_segments(events, duration, cfg);
    if cfg.auto_zoom_on_click {
        let mut clicks = plan_zooms_from_clicks(events, duration, cfg);
        // An explicit toggle owns its whole interval, even in mixed mode.
        let mut manual = 0;
        clicks.retain(|click| {
            while manual < segments.len() && segments[manual].end <= click.start {
                manual += 1;
            }
            manual == segments.len() || segments[manual].start >= click.end
        });
        segments.extend(clicks);
    }
    segments.sort_by(|a, b| a.start.total_cmp(&b.start));
    segments
}

/// Pair up manual zoom marks into in→out segments: marks 0&1 are one zoom, 2&3 the next,
/// etc. A final unpaired press holds the zoom to the end of the clip.
fn manual_toggle_segments(
    events: &[InputEvent],
    duration: f64,
    cfg: &ZoomConfig,
) -> Vec<ZoomKeyframe> {
    let mut marks: Vec<(f64, DVec2)> = events
        .iter()
        .filter(|e| e.is_zoom_mark())
        .filter_map(|e| e.pos().map(|p| (e.t(), p)))
        .collect();
    marks.sort_by(|a, b| a.0.total_cmp(&b.0));

    let mut out = Vec::new();
    let mut i = 0;
    while i < marks.len() {
        let in_t = marks[i].0;
        let out_t = marks.get(i + 1).map_or(duration, |m| m.0);
        let start = (in_t - cfg.pre_roll).max(0.0);
        let end = out_t.min(duration);
        if end > start {
            out.push(ZoomKeyframe {
                start,
                end,
                amount: cfg.amount,
                mode: ZoomMode::Auto,
                edge_snap_ratio: cfg.edge_snap_ratio,
                style: ZoomStyle::Smooth,
            });
        }
        i += 2; // skip the matching zoom-out press
    }
    out
}

/// Rebuild from clicks and drag starts, ignoring manual toggles and the recording preference.
#[must_use]
pub fn plan_zooms_from_clicks(
    events: &[InputEvent],
    duration: f64,
    cfg: &ZoomConfig,
) -> Vec<ZoomKeyframe> {
    // 1. Gather the deliberate "points of interest" from clicks/drag-starts.
    let mut triggers: Vec<(f64, DVec2)> = events
        .iter()
        .filter(|e| e.is_click_trigger())
        .filter_map(|e| e.pos().map(|p| (e.t(), p)))
        // A click outside the recorded area (the panel, another display) isn't in the shot.
        .filter(|(_, p)| (0.0..=1.0).contains(&p.x) && (0.0..=1.0).contains(&p.y))
        .collect();
    triggers.sort_by(|a, b| a.0.total_cmp(&b.0));
    if triggers.is_empty() {
        return Vec::new();
    }

    // 2. Greedy spatial-temporal clustering (debounce rapid/co-located clicks).
    let mut clusters: Vec<Cluster> = Vec::new();
    for (t, pos) in triggers {
        if let Some(c) = clusters.last_mut() {
            if t - c.last_t <= cfg.merge_gap && pos.distance(c.centroid()) <= cfg.merge_radius {
                c.last_t = t;
                c.sum += pos;
                c.count += 1;
                continue;
            }
        }
        clusters.push(Cluster {
            first_t: t,
            last_t: t,
            sum: pos,
            count: 1,
        });
    }

    // 3. Cluster -> segment, extending the hold by nearby ongoing activity
    //    (drags, scrolls, typing) so a zoom does not drop mid-interaction.
    let activity: Vec<_> = events
        .iter()
        .filter(|e| e.is_activity() && !e.is_zoom_mark())
        .collect();
    let mut segments: Vec<ZoomKeyframe> = Vec::with_capacity(clusters.len());
    for c in &clusters {
        let start = (c.first_t - cfg.pre_roll).max(0.0);
        let centroid = c.centroid();
        let mut last_activity = c.last_t;
        let start_idx = activity.partition_point(|e| e.t() <= last_activity);
        for e in &activity[start_idx..] {
            let te = e.t();
            if last_activity + cfg.hold >= duration || te > last_activity + cfg.hold {
                break;
            }
            let near = match e.pos() {
                Some(p) => p.distance(centroid) <= cfg.merge_radius * 1.5,
                None => true, // typing sustains regardless of position
            };
            if near {
                last_activity = te;
            }
        }

        let end = (last_activity + cfg.hold).min(duration);
        if end > start {
            segments.push(ZoomKeyframe {
                start,
                end,
                amount: cfg.amount,
                mode: ZoomMode::Auto,
                edge_snap_ratio: cfg.edge_snap_ratio,
                style: ZoomStyle::Smooth,
            });
        }
    }

    // 4. Frequency limiting: a segment starting within the min re-zoom interval of the
    //    previous one joins it, so the result never feels like motion sickness. A join
    //    that would outgrow `max_zoom_len` is dropped instead: the camera settles back
    //    out rather than staying zoomed through a whole busy stretch.
    let mut merged: Vec<ZoomKeyframe> = Vec::with_capacity(segments.len());
    for seg in segments {
        if let Some(prev) = merged.last_mut() {
            if seg.start < prev.end + cfg.min_rezoom_interval {
                let end = prev.end.max(seg.end);
                if cfg.max_zoom_len <= 0.0 || end - prev.start <= cfg.max_zoom_len {
                    prev.end = end;
                }
                continue;
            }
        }
        merged.push(seg);
    }

    // 5. At most `max_per_minute` zooms start in any 60 s window (earliest ones win).
    if cfg.max_per_minute <= 0.0 {
        return merged;
    }
    let mut kept: Vec<ZoomKeyframe> = Vec::with_capacity(merged.len());
    let mut first = 0;
    for seg in merged {
        while first < kept.len() && seg.start - kept[first].start >= 60.0 {
            first += 1;
        }
        let recent = kept.len() - first;
        if (recent as f64) < cfg.max_per_minute {
            kept.push(seg);
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::MouseButton;

    /// Click-to-zoom is off by default now (manual hotkey is the default trigger);
    /// these click-pathway tests opt it back on.
    fn click_cfg() -> ZoomConfig {
        ZoomConfig {
            auto_zoom_on_click: true,
            ..ZoomConfig::default()
        }
    }

    fn click(t: f64, x: f64, y: f64) -> InputEvent {
        InputEvent::Click {
            t,
            pos: DVec2::new(x, y),
            button: MouseButton::Left,
        }
    }

    #[test]
    fn rebuilding_from_clicks_ignores_marks_even_during_the_hold() {
        let mark = |t| InputEvent::ZoomMark {
            t,
            pos: DVec2::ZERO,
        };
        let events = [mark(1.0), click(2.0, 0.0, 0.0), mark(3.0)];
        let cfg = ZoomConfig::default();
        let clicks = plan_zooms_from_clicks(&events, 8.0, &cfg);
        assert_eq!(clicks, plan_zooms_from_clicks(&events[1..2], 8.0, &cfg));
        assert_eq!(clicks.len(), 1);
        assert_eq!(
            plan_zooms(&events, 8.0, &click_cfg()),
            plan_zooms(&events, 8.0, &cfg)
        );
    }

    #[test]
    fn no_triggers_no_zooms() {
        let cfg = click_cfg();
        let events = [
            InputEvent::Move {
                t: 0.1,
                pos: DVec2::new(0.5, 0.5),
            },
            InputEvent::Move {
                t: 0.2,
                pos: DVec2::new(0.51, 0.5),
            },
        ];
        assert!(plan_zooms(&events, 5.0, &cfg).is_empty());
    }

    #[test]
    fn rapid_colocated_clicks_debounce_to_one_segment() {
        let cfg = click_cfg();
        // Three quick clicks at the same spot.
        let events = [
            click(1.0, 0.3, 0.3),
            click(1.2, 0.31, 0.29),
            click(1.4, 0.30, 0.31),
        ];
        let zooms = plan_zooms(&events, 10.0, &cfg);
        assert_eq!(zooms.len(), 1, "rapid co-located clicks must merge");
    }

    #[test]
    fn distant_clicks_in_time_make_separate_segments() {
        let cfg = click_cfg();
        // Two clicks far apart in time and space -> two zooms.
        let events = [click(1.0, 0.2, 0.2), click(8.0, 0.8, 0.8)];
        let zooms = plan_zooms(&events, 12.0, &cfg);
        assert_eq!(zooms.len(), 2);
        assert!(zooms[0].end < zooms[1].start);
    }

    #[test]
    fn close_in_time_segments_merge_for_frequency_limit() {
        let cfg = click_cfg();
        // Two clusters whose holds would overlap within min_rezoom_interval -> merged.
        let events = [click(1.0, 0.2, 0.2), click(2.2, 0.8, 0.8)];
        let zooms = plan_zooms(&events, 12.0, &cfg);
        assert_eq!(
            zooms.len(),
            1,
            "near-adjacent zooms merge to avoid seasickness"
        );
    }

    #[test]
    fn segments_respect_min_rezoom_spacing() {
        let cfg = click_cfg();
        let events = [click(1.0, 0.2, 0.2), click(8.0, 0.8, 0.8)];
        let zooms = plan_zooms(&events, 12.0, &cfg);
        for w in zooms.windows(2) {
            assert!(w[1].start >= w[0].end + cfg.min_rezoom_interval - 1e-9);
        }
    }

    #[test]
    fn pre_roll_never_goes_negative() {
        let cfg = click_cfg();
        let events = [click(0.05, 0.5, 0.5)];
        let zooms = plan_zooms(&events, 5.0, &cfg);
        assert_eq!(zooms.len(), 1);
        assert!(zooms[0].start >= 0.0);
    }

    #[test]
    fn clicks_do_not_zoom_in_manual_mode() {
        // Default config = manual: clicks alone seed nothing.
        let cfg = ZoomConfig::default();
        assert!(!cfg.auto_zoom_on_click);
        let events = [click(1.0, 0.3, 0.3), click(5.0, 0.7, 0.7)];
        assert!(plan_zooms(&events, 8.0, &cfg).is_empty());
    }

    /// A busy minute (a click every 2 s, hopping around the screen) must stay calm: a few
    /// zooms, none longer than the cap, never two starting within 3 s, and at most the
    /// per-minute limit in any 60 s window.
    #[test]
    fn a_busy_minute_of_clicks_gets_a_few_calm_zooms() {
        let cfg = click_cfg();
        // Five spots, each more than a merge radius from the one before it.
        let events: Vec<InputEvent> = (0..30_u32)
            .map(|i| {
                let a = f64::from(i % 5);
                click(f64::from(i) * 2.0, 0.15 + a * 0.17, 0.8 - a * 0.13)
            })
            .collect();
        let zooms = plan_zooms(&events, 62.0, &cfg);
        let n = zooms.len();
        assert!((3..=6).contains(&n), "got {n} zooms");
        for w in zooms.windows(2) {
            let gap = w[1].start - w[0].start;
            assert!(gap >= 3.0, "zooms start {gap}s apart");
        }
        for z in &zooms {
            let len = z.end - z.start;
            assert!(len <= cfg.max_zoom_len + 1e-9, "a {len}s zoom");
            let in_window = |o: &&ZoomKeyframe| o.start >= z.start && o.start - z.start < 60.0;
            assert!(zooms.iter().filter(in_window).count() <= 4);
        }
    }

    #[test]
    fn a_zoom_holds_while_the_user_keeps_typing_there() {
        let cfg = click_cfg();
        let mut events = vec![click(1.0, 0.2, 0.2)];
        events.extend((2..30).map(|t| InputEvent::KeyType { t: f64::from(t) }));
        let zooms = plan_zooms_from_clicks(&events, 32.0, &cfg);
        assert_eq!(zooms.len(), 1);
        assert!(zooms[0].end > 29.0, "{}", zooms[0].end);
    }

    #[test]
    fn the_minute_window_expires_only_kept_starts_at_exactly_sixty_seconds() {
        let cfg = ZoomConfig {
            pre_roll: 0.0,
            max_per_minute: 2.0,
            ..click_cfg()
        };
        let events = [0.0, 10.0, 50.0, 60.0, 65.0, 70.0].map(|t| click(t, 0.5, 0.5));
        let zooms = plan_zooms_from_clicks(&events, 80.0, &cfg);
        let starts: Vec<_> = zooms.iter().map(|z| z.start).collect();
        assert_eq!(starts, [0.0, 10.0, 60.0, 70.0]);
    }

    #[test]
    fn no_limits_when_the_caps_are_off() {
        let cfg = ZoomConfig {
            max_zoom_len: 0.0,
            max_per_minute: 0.0,
            ..click_cfg()
        };
        let events: Vec<InputEvent> = (0..30_u32)
            .map(|i| click(f64::from(i) * 2.0, 0.2, 0.2))
            .collect();
        let zooms = plan_zooms(&events, 62.0, &cfg);
        assert_eq!(zooms.len(), 1, "one spot clicked steadily is one long zoom");
    }

    #[test]
    fn zoom_mark_seeds_a_zoom_even_in_manual_mode() {
        let cfg = ZoomConfig::default();
        let events = [InputEvent::ZoomMark {
            t: 2.0,
            pos: DVec2::new(0.4, 0.6),
        }];
        let zooms = plan_zooms(&events, 8.0, &cfg);
        assert_eq!(zooms.len(), 1, "manual zoom mark must seed a zoom");
    }
}
