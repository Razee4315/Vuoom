//! Raw, QPC-stamped global input events in physical virtual-desktop pixels.
//!
//! These are produced by the platform recorder and later normalized (per captured
//! region) into [`vuoom_zoom::InputEvent`] for the auto-zoom planner.

/// Which mouse button an event refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    X1,
    X2,
}

/// Which pointer the system is showing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorKind {
    Arrow,
    /// The I-beam over text.
    Text,
    /// The pointing hand over a link.
    Hand,
    Cross,
    /// Resize arrows: left-right, up-down, and the two diagonals.
    ResizeH,
    ResizeV,
    ResizeNwse,
    ResizeNesw,
    /// The four-way move arrow.
    Move,
    /// A pointer an app drew itself (or one not listed here).
    Other,
}

/// What a raw event represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawEventKind {
    Move,
    ButtonDown(MouseButton),
    ButtonUp(MouseButton),
    /// Wheel scroll with a signed delta (wheel units).
    Scroll(i32),
    /// Key pressed (Win32 virtual-key code).
    KeyDown(u16),
    /// Key released (Win32 virtual-key code).
    KeyUp(u16),
    /// The pointer changed to this kind (at the event's position).
    Cursor(CursorKind),
}

/// A single raw input event: a QPC timestamp, physical coordinates, and what happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawEvent {
    /// `QueryPerformanceCounter` value at the instant the event arrived.
    pub qpc: i64,
    /// Physical virtual-desktop X (may be negative on secondary monitors).
    pub x: i32,
    /// Physical virtual-desktop Y.
    pub y: i32,
    pub kind: RawEventKind,
}

/// Keep the last position between samples, including the one just before a click or stop.
#[cfg(any(windows, target_os = "macos", test))]
pub(crate) struct EventSink {
    tx: std::sync::mpsc::Sender<RawEvent>,
    interval: i64,
    last: Option<i64>,
    pending: Option<RawEvent>,
}

#[cfg(any(windows, target_os = "macos", test))]
impl EventSink {
    pub(crate) fn new(tx: std::sync::mpsc::Sender<RawEvent>, freq: i64) -> Self {
        Self {
            tx,
            interval: freq.unsigned_abs().div_ceil(250) as i64,
            last: None,
            pending: None,
        }
    }

    pub(crate) fn send(&mut self, event: RawEvent) {
        if event.kind == RawEventKind::Move {
            self.pending = Some(event);
            if self.last.is_none_or(|t| event.qpc - t >= self.interval) {
                self.flush();
            }
        } else {
            self.flush();
            let _ = self.tx.send(event);
        }
    }

    fn flush(&mut self) {
        if let Some(event) = self.pending.take() {
            self.last = Some(event.qpc);
            let _ = self.tx.send(event);
        }
    }
}

#[cfg(any(windows, target_os = "macos", test))]
impl Drop for EventSink {
    fn drop(&mut self) {
        self.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moves_keep_the_latest_position_before_boundaries_and_stop() {
        use RawEventKind::{ButtonDown, ButtonUp, Cursor, KeyDown, KeyUp, Move, Scroll};
        let (tx, rx) = std::sync::mpsc::channel();
        let mut sink = EventSink::new(tx, 1_000);
        let event = |x, kind| RawEvent {
            qpc: i64::from(x),
            x,
            y: -x,
            kind,
        };
        for x in 0..=5 {
            sink.send(event(x, Move));
        }
        let moves: Vec<_> = rx.try_iter().collect();
        assert_eq!(moves, [event(0, Move), event(4, Move)]);
        let mut x = 6;
        for kind in [
            ButtonDown(MouseButton::Left),
            Scroll(120),
            KeyDown(65),
            KeyUp(65),
            Cursor(CursorKind::Text),
            ButtonUp(MouseButton::Left),
        ] {
            sink.send(event(x, Move));
            sink.send(event(x + 1, kind));
            assert_eq!(rx.try_recv(), Ok(event(x, Move)));
            assert_eq!(rx.try_recv(), Ok(event(x + 1, kind)));
            x += 2;
        }
        sink.send(event(x, Move));
        drop(sink);
        assert_eq!(rx.try_recv(), Ok(event(x, Move)));
    }
}
