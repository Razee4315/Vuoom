//! The built-in sample clip: a short make-believe take, so the editor can be tried (and
//! Vuoom's zooms seen) before recording anything. It goes through the same frame store, zoom
//! planner and pointer as a real take, so nothing about it is special once loaded.

use crate::frame_store::{FrameStore, FrameWriter};
use glam::DVec2;
use vuoom_capture::CapturedFrame;
use vuoom_zoom::{InputEvent, MouseButton};

pub const WIDTH: u32 = 1600;
pub const HEIGHT: u32 = 900;
pub const FPS: u32 = 30;
pub const SECONDS: u32 = 10;

const BACKDROP: [u8; 3] = [46, 38, 34];
const PANEL: [u8; 3] = [251, 250, 249];
const SIDEBAR: [u8; 3] = [240, 237, 235];
const INK: [u8; 3] = [62, 54, 50];
const SOFT: [u8; 3] = [200, 194, 190];
const ACCENT: [u8; 3] = [77, 72, 229];
const TEXT_HEIGHT: u32 = 12;

/// Fill a rectangle of a BGRA image `WIDTH` wide with the BGR color `c`.
fn rect(px: &mut [u8], (x, y, w, h): (u32, u32, u32, u32), c: [u8; 3]) {
    let stride = WIDTH as usize * 4;
    let color = [c[0], c[1], c[2], 255];
    for row in y as usize..(y + h).min(HEIGHT) as usize {
        let at = row * stride + x as usize * 4;
        let end = (at + w as usize * 4).min((row + 1) * stride);
        px[at..end].as_chunks_mut::<4>().0.fill(color);
    }
}

/// A line of make-believe text: word-sized bars, `seed` choosing their lengths.
fn text_line(px: &mut [u8], (x, y): (u32, u32), width: u32, seed: u32, c: [u8; 3]) {
    let mut at = x;
    let mut k = seed;
    while at < x + width {
        k = k.wrapping_mul(2_654_435_761).wrapping_add(13);
        let word = 26 + (k >> 27) * 5;
        rect(px, (at, y, word.min(x + width - at), TEXT_HEIGHT), c);
        at += word + 12;
    }
}

/// Advance the picture to `t` seconds and return the rows touched (bottom exclusive).
/// With no earlier picture, paint the whole window.
fn paint(px: &mut [u8], from: Option<f64>, t: f64) -> (u32, u32) {
    let mut band = (HEIGHT, 0);
    let mut changed = |y: u32, h: u32| {
        band.0 = band.0.min(y);
        band.1 = band.1.max(y + h);
    };
    if from.is_none() {
        rect(px, (0, 0, WIDTH, HEIGHT), BACKDROP);
        rect(px, (80, 60, 1440, 780), PANEL);
        rect(px, (80, 60, 1440, 56), SIDEBAR);
        rect(px, (80, 116, 300, 724), SIDEBAR);
        changed(0, HEIGHT);
    }
    let selection = |time: f64| (time / 2.0) as usize % 5;
    if from.map(selection) != Some(selection(t)) {
        for (i, seed) in [3u32, 8, 21, 34, 55].iter().enumerate() {
            let y = 150 + i as u32 * 54;
            let color = if selection(t) == i { SOFT } else { SIDEBAR };
            rect(px, (96, y - 14, 268, 40), color);
            text_line(px, (116, y), 200, *seed, INK);
            changed(y - 14, 40);
        }
    }
    // Each line only grows, with the same word breaks on every repaint.
    let typed = |time: f64| (time * 34.0) as u32;
    let first = typed(from.unwrap_or_default()) / 24;
    let chars = typed(t);
    for line in first..chars.div_ceil(24).min(14) {
        let width = (chars - line * 24).min(24) * 40;
        let color = if line % 5 == 0 { ACCENT } else { INK };
        let y = 170 + line * 40;
        text_line(px, (430, y), width, line * 7 + 1, color);
        changed(y, TEXT_HEIGHT);
    }
    let pressed = |time: f64| time >= 6.2;
    if from.map(pressed) != Some(pressed(t)) {
        let button = if pressed(t) { ACCENT } else { SOFT };
        rect(px, (1240, 740, 220, 60), button);
        text_line(px, (1280, 764), 140, 5, PANEL);
        changed(740, 60);
    }
    band
}

fn frame_into(t: f64, mut px: Vec<u8>) -> Vec<u8> {
    px.resize(WIDTH as usize * HEIGHT as usize * 4, 0);
    paint(&mut px, None, t);
    px
}

/// Write the clip in order, keeping the window background in the writer's two buffers.
pub fn write_frames(
    mut writer: FrameWriter,
    start_qpc: i64,
    tick: f64,
) -> Result<FrameStore, String> {
    let time = |i: u32| f64::from(i) / f64::from(FPS);
    for i in 0..SECONDS * FPS {
        let (bgra, dirty) = if let Some(mut spare) = writer.take_spare() {
            // The writer retained frame i-1 and returned i-2 (or i-1 for a duplicate).
            // Repaint both steps so the buffer is current and the band covers every
            // difference from the retained frame, including line and selection changes.
            let band = paint(&mut spare, Some(time(i.saturating_sub(2))), time(i));
            (spare, Some(band))
        } else {
            (frame_into(time(i), Vec::new()), None)
        };
        // Most deltas touch a single text line. Keep their strips close to that height.
        writer.push_with_strip_height(
            CapturedFrame {
                width: WIDTH,
                height: HEIGHT,
                bgra,
                qpc: start_qpc + (f64::from(i) * tick) as i64,
                dirty,
            },
            TEXT_HEIGHT,
        )?;
    }
    writer.finish()
}

/// A pointer glide from `a` to `b` between two times.
fn glide(events: &mut Vec<InputEvent>, (t0, t1): (f64, f64), a: DVec2, b: DVec2) {
    let steps = ((t1 - t0) * 60.0) as u32;
    for k in 0..=steps {
        let u = f64::from(k) / f64::from(steps.max(1));
        let eased = u * u * (3.0 - 2.0 * u);
        events.push(InputEvent::Move {
            t: t0 + (t1 - t0) * u,
            pos: a.lerp(b, eased),
        });
    }
}

/// The sample's input log: the pointer moves around the window and clicks three things.
#[must_use]
pub fn events() -> Vec<InputEvent> {
    let (list, doc, button) = (
        DVec2::new(0.14, 0.26),
        DVec2::new(0.42, 0.34),
        DVec2::new(0.84, 0.85),
    );
    let mut log = Vec::new();
    glide(&mut log, (0.2, 1.0), DVec2::new(0.6, 0.6), list);
    log.push(InputEvent::Click {
        t: 1.2,
        pos: list,
        button: MouseButton::Left,
    });
    glide(&mut log, (2.4, 3.2), list, doc);
    log.push(InputEvent::Click {
        t: 3.4,
        pos: doc,
        button: MouseButton::Left,
    });
    glide(&mut log, (5.0, 6.0), doc, button);
    log.push(InputEvent::Click {
        t: 6.2,
        pos: button,
        button: MouseButton::Left,
    });
    log
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incremental_store_matches_full_paints() {
        let dir = tempfile::tempdir().unwrap();
        let writer = FrameWriter::create(dir.path().to_owned()).unwrap();
        let store = write_frames(writer, 100, 10.0).unwrap();
        assert_eq!(store.len(), (SECONDS * FPS) as usize);
        // Include line wraps, sidebar changes, the button press and the still tail.
        for i in [
            0, 1, 2, 21, 22, 23, 59, 60, 61, 185, 186, 187, 296, 297, 299,
        ] {
            let stored = store.frame(i).unwrap();
            assert_eq!(stored.qpc, 100 + i as i64 * 10);
            assert!(
                *stored.bgra == frame(i as f64 / f64::from(FPS)),
                "frame {i}"
            );
        }
    }

    #[test]
    fn a_recycled_frame_is_fully_repainted() {
        let old = frame(7.0);
        let buffer = old.as_ptr();
        let reused = frame_into(0.0, old);
        assert_eq!(reused.as_ptr(), buffer);
        assert_eq!(reused, frame(0.0));
    }

    fn frame(t: f64) -> Vec<u8> {
        frame_into(t, Vec::new())
    }

    #[test]
    fn a_frame_is_the_size_it_says_and_opaque() {
        let px = frame(1.0);
        assert_eq!(px.len(), WIDTH as usize * HEIGHT as usize * 4);
        assert!(px.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
    }

    #[test]
    fn the_picture_changes_as_the_take_goes_on() {
        assert!(frame(0.5) != frame(4.0));
        // The button lights up when it is pressed.
        assert!(frame(6.0) != frame(6.4));
    }

    #[test]
    fn the_log_is_in_order_and_has_the_clicks() {
        let log = events();
        assert!(log.windows(2).all(|w| w[0].t() <= w[1].t()));
        let clicks = log.iter().filter(|e| e.is_click_trigger()).count();
        assert_eq!(clicks, 3);
    }
}
