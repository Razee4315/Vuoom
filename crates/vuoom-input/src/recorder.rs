//! Global low-level mouse + keyboard hooks on a dedicated thread → QPC-stamped events.
//!
//! `WH_MOUSE_LL` / `WH_KEYBOARD_LL` require a message pump on the installing thread, so the
//! recorder owns a thread that pumps and forwards events over a channel. Events are stamped
//! with QPC the instant they arrive. See `docs/04-Input-and-AutoZoom.md` Part A.
//! (Compile-verified on CI; runtime needs a real interactive Windows session.)

use crate::clock::Clock;
use crate::event::{EventSink, MouseButton, RawEvent, RawEventKind};
use std::cell::{Cell, RefCell};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{
    HANDLE, HINSTANCE, LPARAM, LRESULT, WAIT_OBJECT_0, WAIT_TIMEOUT, WPARAM,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{CreateEventW, SetEvent, INFINITE};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, MsgWaitForMultipleObjectsEx, PeekMessageW, SetWindowsHookExW,
    TranslateMessage, UnhookWindowsHookEx, HC_ACTION, KBDLLHOOKSTRUCT, MSG, MSLLHOOKSTRUCT,
    MWMO_INPUTAVAILABLE, PM_NOREMOVE, PM_REMOVE, QS_ALLINPUT, WH_KEYBOARD_LL, WH_MOUSE_LL,
    WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
    WM_XBUTTONDOWN, WM_XBUTTONUP,
};

thread_local! {
    static TX: RefCell<Option<EventSink>> = const { RefCell::new(None) };
    static POINTER: Cell<Option<(i32, i32)>> = const { Cell::new(None) };
    static CLOCK: Clock = Clock::new();
}

fn emit(kind: RawEventKind, x: i32, y: i32) {
    let qpc = CLOCK.with(Clock::now);
    TX.with(|t| {
        if let Some(tx) = t.borrow_mut().as_mut() {
            tx.send(RawEvent { qpc, x, y, kind });
        }
    });
}

fn xbutton(mouse_data: u32) -> MouseButton {
    if (mouse_data >> 16) & 0xffff == 1 {
        MouseButton::X1
    } else {
        MouseButton::X2
    }
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let info = &*(lparam.0 as *const MSLLHOOKSTRUCT);
        let kind = match wparam.0 as u32 {
            WM_MOUSEMOVE => Some(RawEventKind::Move),
            WM_LBUTTONDOWN => Some(RawEventKind::ButtonDown(MouseButton::Left)),
            WM_LBUTTONUP => Some(RawEventKind::ButtonUp(MouseButton::Left)),
            WM_RBUTTONDOWN => Some(RawEventKind::ButtonDown(MouseButton::Right)),
            WM_RBUTTONUP => Some(RawEventKind::ButtonUp(MouseButton::Right)),
            WM_MBUTTONDOWN => Some(RawEventKind::ButtonDown(MouseButton::Middle)),
            WM_MBUTTONUP => Some(RawEventKind::ButtonUp(MouseButton::Middle)),
            WM_XBUTTONDOWN => Some(RawEventKind::ButtonDown(xbutton(info.mouseData))),
            WM_XBUTTONUP => Some(RawEventKind::ButtonUp(xbutton(info.mouseData))),
            WM_MOUSEWHEEL => {
                let delta = i32::from(((info.mouseData >> 16) & 0xffff) as i16);
                Some(RawEventKind::Scroll(delta))
            }
            _ => None,
        };
        if let Some(kind) = kind {
            emit(kind, info.pt.x, info.pt.y);
            POINTER.with(|p| p.set(Some((info.pt.x, info.pt.y))));
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

unsafe extern "system" fn key_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let info = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        let vk = info.vkCode as u16;
        let kind = match wparam.0 as u32 {
            WM_KEYDOWN | WM_SYSKEYDOWN => Some(RawEventKind::KeyDown(vk)),
            WM_KEYUP | WM_SYSKEYUP => Some(RawEventKind::KeyUp(vk)),
            _ => None,
        };
        if let Some(kind) = kind {
            let down = matches!(kind, RawEventKind::KeyDown(_));
            emit(kind, 0, 0);
            // One of Vuoom's own hotkeys: it has been logged and counted, and stops here, so
            // the app being recorded never gets it (see `chords`).
            if crate::chords::hook_key(vk, down) {
                return LRESULT(1);
            }
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

// Sample on the pump, never inside the hook. Sleep indefinitely when the mouse is idle.
fn shape_wait(pending: bool, elapsed: Duration) -> u32 {
    if !pending {
        return INFINITE;
    }
    let remaining = Duration::from_millis(25).saturating_sub(elapsed);
    remaining.as_nanos().div_ceil(1_000_000) as u32
}

fn sample_pointer(last: &mut Option<Instant>) -> u32 {
    let pending = POINTER.with(Cell::get);
    let elapsed = last.map_or(Duration::MAX, |t| t.elapsed());
    let wait = shape_wait(pending.is_some(), elapsed);
    if wait != 0 {
        return wait;
    }
    if let Some((x, y)) = POINTER.with(Cell::take) {
        *last = Some(Instant::now());
        if let Some(shape) = crate::cursor_watch::changed() {
            emit(RawEventKind::Cursor(shape), x, y);
        }
    }
    INFINITE
}

fn stop_event() -> Option<OwnedHandle> {
    // SAFETY: a new unnamed event, owned until the pump and recorder both let go.
    unsafe {
        let event = CreateEventW(None, true, false, None).ok()?;
        Some(OwnedHandle::from_raw_handle(event.0))
    }
}

fn pump_ready(stop: &OwnedHandle, timeout: u32) -> bool {
    // SAFETY: the event stays live through the wait. Stop wins over queued input.
    let result = unsafe {
        MsgWaitForMultipleObjectsEx(
            Some(&[HANDLE(stop.as_raw_handle())]),
            timeout,
            QS_ALLINPUT,
            MWMO_INPUTAVAILABLE,
        )
    };
    result == WAIT_TIMEOUT || result.0 == WAIT_OBJECT_0.0 + 1
}

/// A running global input recorder. Forwards QPC-stamped events to its [`Receiver`];
/// dropping it (or calling [`InputRecorder::stop`]) ends capture.
pub struct InputRecorder {
    stop: Option<Arc<OwnedHandle>>,
    hooks: (bool, bool),
    handle: Option<JoinHandle<()>>,
}

impl InputRecorder {
    /// Install global mouse + keyboard hooks on a dedicated pump thread, returning the
    /// recorder and the receiver of QPC-stamped events.
    #[must_use]
    pub fn start() -> (Self, Receiver<RawEvent>) {
        let (tx, rx) = channel::<RawEvent>();
        let (ready_tx, ready_rx) = channel();
        let stop = stop_event().map(Arc::new);
        let event = stop.clone();

        crate::chords::hook_reset();
        let handle = thread::spawn(move || {
            let Some(event) = event else { return };
            let sink = EventSink::new(tx, CLOCK.with(Clock::freq));
            TX.with(|t| *t.borrow_mut() = Some(sink));
            // SAFETY: standard Win32 low-level hook install + message pump on this thread.
            unsafe {
                let mut msg = MSG::default();
                let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                let hmod = GetModuleHandleW(None).unwrap_or_default();
                let hinst = HINSTANCE(hmod.0);
                let mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), Some(hinst), 0).ok();
                let kbd = SetWindowsHookExW(WH_KEYBOARD_LL, Some(key_proc), Some(hinst), 0).ok();

                let _ = ready_tx.send((mouse.is_some(), kbd.is_some()));
                let mut last_shape = None;
                while pump_ready(&event, sample_pointer(&mut last_shape)) {
                    if PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        if msg.message == WM_QUIT {
                            break;
                        }
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }

                if let Some(h) = mouse {
                    let _ = UnhookWindowsHookEx(h);
                }
                if let Some(h) = kbd {
                    let _ = UnhookWindowsHookEx(h);
                }
            }
            TX.with(|t| *t.borrow_mut() = None);
        });

        let hooks = ready_rx.recv().unwrap_or_default();
        (
            Self {
                stop,
                hooks,
                handle: Some(handle),
            },
            rx,
        )
    }

    /// Whether the mouse and keyboard hooks were installed, respectively.
    #[must_use]
    pub fn hook_status(&self) -> (bool, bool) {
        self.hooks
    }

    /// Stop capture and join the pump thread.
    pub fn stop(&mut self) {
        if let Some(event) = self.stop.take() {
            // SAFETY: the recorder owns a live event until after this call.
            let _ = unsafe { SetEvent(HANDLE(event.as_raw_handle())) };
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for InputRecorder {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_checks_are_bounded_even_during_a_drag() {
        assert_eq!(shape_wait(false, Duration::MAX), INFINITE);
        assert_eq!(shape_wait(true, Duration::from_micros(24_999)), 1);
        assert_eq!(shape_wait(true, Duration::from_millis(25)), 0);
    }

    #[test]
    fn stop_wakes_the_pump_without_a_posted_message() {
        let event = stop_event().unwrap();
        // SAFETY: the event stays live for the test.
        unsafe { SetEvent(HANDLE(event.as_raw_handle())) }.unwrap();
        assert!(!pump_ready(&event, 100));
    }

    #[test]
    fn missing_keyboard_hook_is_reported_separately() {
        let recorder = InputRecorder {
            stop: None,
            hooks: (true, false),
            handle: None,
        };
        assert_eq!(recorder.hook_status(), (true, false));
    }
}
