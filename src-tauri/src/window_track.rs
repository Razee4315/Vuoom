//! Where a recorded window sits on the desktop through a take.
//!
//! A window recording follows its window, but input events come in desktop pixels. This
//! watches the window's position and moves each event back by however far the window had
//! gone, so clicks, zooms and the re-drawn pointer stay on what they pointed at.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use vuoom_input::{Clock, RawEvent};

use crate::zoom_chord::ChordMark;

/// How often the position is read.
const EVERY: Duration = Duration::from_millis(30);

/// A window that is being watched. [`Self::finish`] returns where it went.
pub struct WindowTrack {
    stop: Arc<AtomicBool>,
    moves: Arc<Mutex<Moves>>,
    handle: Option<JoinHandle<()>>,
}

impl WindowTrack {
    /// Watch `hwnd`, whose content was at `origin` (desktop pixels) when the recording was
    /// set up.
    #[must_use]
    pub fn start(hwnd: isize, origin: (i32, i32)) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let moves = Arc::new(Mutex::new(Moves::default()));
        let (done, log) = (Arc::clone(&stop), Arc::clone(&moves));
        let handle = std::thread::spawn(move || {
            let clock = Clock::new();
            let mut last = (0, 0);
            while !done.load(Ordering::Relaxed) {
                if let Some((x, y)) = crate::windows_list::content_origin(hwnd) {
                    let by = (x - origin.0, y - origin.1);
                    if by != last {
                        last = by;
                        if let Ok(mut log) = log.lock() {
                            log.0.push((clock.now(), by));
                        }
                    }
                }
                std::thread::park_timeout(EVERY);
            }
        });
        Self {
            stop,
            moves,
            handle: Some(handle),
        }
    }

    /// Stop watching and return where the window went.
    #[must_use]
    pub fn finish(mut self) -> Moves {
        self.halt();
        self.moves
            .lock()
            .map(|mut m| std::mem::take(&mut *m))
            .unwrap_or_default()
    }

    fn halt(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            handle.thread().unpark();
            let _ = handle.join();
        }
    }
}

impl Drop for WindowTrack {
    fn drop(&mut self) {
        self.halt();
    }
}

/// How far a window was from where it started: from each instant on, in desktop pixels.
#[derive(Debug, Default)]
pub struct Moves(Vec<(i64, (i32, i32))>);

impl Moves {
    fn at(&self, qpc: i64) -> (i32, i32) {
        let i = self.0.partition_point(|&(from, _)| from <= qpc);
        i.checked_sub(1).map_or((0, 0), |i| self.0[i].1)
    }

    /// Put the take's input back where it would have been had the window stayed put.
    pub fn undo(&self, events: &mut [RawEvent], marks: &mut [ChordMark]) {
        if self.0.is_empty() {
            return;
        }
        for e in events {
            let (dx, dy) = self.at(e.qpc);
            (e.x, e.y) = (e.x - dx, e.y - dy);
        }
        for m in marks {
            let (dx, dy) = self.at(m.qpc);
            (m.x, m.y) = (m.x - dx, m.y - dy);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vuoom_input::RawEventKind;

    #[test]
    fn input_stays_on_what_it_pointed_at_after_the_window_moves() {
        // The window goes 500 px right at 10, then 40 px down at 20.
        let moves = Moves(vec![(10, (500, 0)), (20, (500, 40))]);
        let event = |qpc, x, y| RawEvent {
            qpc,
            x,
            y,
            kind: RawEventKind::Move,
        };
        let mut events = [event(9, 100, 100), event(10, 600, 100), event(25, 600, 140)];
        let mut marks = [ChordMark {
            qpc: 30,
            x: 600,
            y: 140,
        }];
        moves.undo(&mut events, &mut marks);
        assert!(events.iter().all(|e| (e.x, e.y) == (100, 100)));
        assert_eq!((marks[0].x, marks[0].y), (100, 100));
    }
}
