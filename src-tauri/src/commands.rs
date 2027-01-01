//! Tauri command surface, the thin bridge from the SolidJS editor to the Rust engine.
//!
//! Commands that need the engine go through [`crate::Engine`], which boots on a background
//! thread at launch; until it's ready they fail with the `"engine-starting"` sentinel and
//! the frontend retries. Heavy commands (capture, composite, encode, disk I/O) are `async`
//! so they run off the main thread and never freeze the UI.

use crate::displays::DisplayInfo;
use crate::hotkey::{RecordingHotkey, StopHotkey};
use crate::region_border::RegionBorder;
use crate::session::{
    AnnotationSet, ClipState, PasteItem, PastedRef, PointerPicture, RecordingSummary,
};
use crate::windows_ext::{copy_file_to_clipboard, exclude_from_capture, include_in_capture};
use crate::{drag_wall, Engine};
use serde::Serialize;
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, LogicalSize, Manager, PhysicalPosition, PhysicalSize};
use vuoom_capture::CropRegion;
use vuoom_project::{
    AudioKind, CameraOverlay, Caption, CaptionStyle, ClickStyle, Color, CropRect, CursorStyle,
    SpeedRegion, Trim, ZoomKeyframe, ZoomStyle,
};

/// Run a heavy or blocking [`crate::session::Session`] call on Tokio's blocking pool so the
/// UI / IPC thread never stalls.
async fn run_blocking<T, F>(app: AppHandle, op: &'static str, task: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce(&crate::session::Session) -> Result<T, String> + Send + 'static,
{
    tauri::async_runtime::spawn_blocking(move || task(app.state::<Engine>().session()?))
        .await
        .map_err(|e| format!("{op}: {e}"))?
}

/// The visible frame around the recorded region, plus the region or window it should avoid.
/// Held as Tauri managed state so the record-flow commands can show/clear it and keep the
/// live recording panel clear of the captured area.
#[derive(Default)]
pub struct BorderState {
    /// A copy of the region chosen by the selector (monitor-relative physical px);
    /// `None` = full screen.
    pub region: Mutex<Option<CropRegion>>,
    /// Virtual-desktop origin of the monitor being recorded (physical px).
    pub origin: Mutex<(i32, i32)>,
    /// Client area of a captured window in virtual-desktop physical px (`None` for display
    /// captures), used to park the live panel away from the recorded window.
    pub avoid_rect: Mutex<Option<Rect>>,
    /// The live strips while recording; dropping them removes the frame.
    pub border: Mutex<Option<RegionBorder>>,
}

// ── Recording flow ───────────────────────────────────────────────────────────────
//
// The whole flow (region selector → countdown → stop bar) runs as overlays INSIDE the
// single main window, no extra WebView2 windows. Spawning a second webview and navigating
// it to the bundled app proved unreliable (a blank-white window that never loaded the page
// on some machines), so we drive the proven main webview instead: go fullscreen for the
// region picker, shrink to a small bar for recording, then restore. The window is excluded
// from the capture the entire time, so none of this overlay UI lands in the recording.

/// Restore the editor window after the overlay flow: drop fullscreen / always-on-top and
/// bring it back maximized (the editor's default state). Always runs, even on an error path.
fn restore_editor(app: &AppHandle) {
    if let Some(main) = app.get_webview_window("main") {
        // Back to an ordinary window: the user's own screenshots and screen shares see it,
        // and it resizes and maximizes again.
        let _ = include_in_capture(&main);
        let _ = main.set_resizable(true);
        let _ = main.set_maximizable(true);
        let _ = main.set_fullscreen(false);
        let _ = main.set_always_on_top(false);
        let _ = main.unminimize();
        // Return the editor's real min size and a sane normal size BEFORE maximizing. The
        // panel phase shrank the window down to the compact/mini panel size and dropped the
        // min constraint to match; without resetting them here, double-clicking the title bar
        // to un-maximize would restore the editor to that tiny panel size (see enter_stopbar).
        #[cfg(target_os = "macos")]
        crate::mac_window::editor(&main);
        let _ = main.set_min_size(Some(LogicalSize::new(EDITOR_MIN_W, EDITOR_MIN_H)));
        let _ = main.set_size(LogicalSize::new(EDITOR_W, EDITOR_H));
        let _ = main.maximize();
        let _ = main.show();
        let _ = main.set_focus();
    }
}

/// Step 1, the user clicked Record: capture the desktop for the selector backdrop, then
/// blow the editor up to fullscreen (excluded from capture) so the in-window region
/// selector covers the display. Returns the backdrop as a `data:image/png;base64,…` URL
/// (empty string if the grab failed, the selector then just shows a dark canvas).
///
/// The recording targets the monitor the editor is on right now, fullscreen lands there,
/// so drag Vuoom to another monitor to record that one.
///
/// Why the screenshot is taken while the window is **hidden** rather than relying on
/// `WDA_EXCLUDEFROMCAPTURE`: on Windows 11 a *fullscreen* excluded window is composited
/// through the direct-flip path and Windows Graphics Capture records its area as solid
/// black (the desktop behind it is never sampled), that produced the blank selector
/// backdrop. Windows 10 happens to composite the desktop behind the excluded window, so it
/// worked there. Hiding the window for the single grab is correct on both.
#[tauri::command]
pub fn enter_overlay(
    app: AppHandle,
    engine: tauri::State<'_, Engine>,
    border: tauri::State<'_, BorderState>,
    monitor_name: Option<String>,
    window_hwnd: Option<f64>,
) -> Result<String, String> {
    let main = app.get_webview_window("main").ok_or("no main window")?;
    // macOS: nothing can be recorded (nor a backdrop grabbed) without Screen Recording
    // access. Asking shows the system prompt the first time; the UI explains the rest.
    #[cfg(target_os = "macos")]
    if !vuoom_capture::screen_access() {
        vuoom_capture::request_screen_access();
        return Err(vuoom_capture::PERMISSION_ERROR.into());
    }
    // What the overlay targets this time: a whole window (its client rect + display), a
    // named display from the picker, or the editor's own monitor when nothing was given.
    enum Target {
        Window {
            hwnd: f64,
            client: (i32, i32, u32, u32),
            mon: crate::session::MonitorInfo,
        },
        Display(crate::session::MonitorInfo),
        Current,
    }
    let target = if let Some(hwnd) = window_hwnd {
        let client = crate::windows_list::client_screen_rect(hwnd as isize)
            .map_err(|e| format!("capture window is gone: {e}"))?;
        let mon = crate::windows_list::window_monitor(hwnd as isize);
        Target::Window { hwnd, client, mon }
    } else if let Some(wanted) = monitor_name.as_ref() {
        // Never another display in its place: that would record something nobody chose.
        let name = crate::displays::find_by_name(wanted).ok_or(DISPLAY_GONE)?;
        Target::Display(crate::session::MonitorInfo {
            name: name.name,
            x: name.x,
            y: name.y,
            w: name.w,
            h: name.h,
        })
    } else {
        Target::Current
    };

    // Resolve the Tauri monitor handle for placement: the window's own display, or the
    // named display matched by geometry (Tauri and GDI enumerate the same set).
    let monitor: Option<tauri::Monitor> = match &target {
        Target::Window { mon, .. } => app
            .available_monitors()
            .ok()
            .and_then(|monitors| {
                monitors.into_iter().find(|m| {
                    m.position().x == mon.x
                        && m.position().y == mon.y
                        && m.size().width == mon.w
                        && m.size().height == mon.h
                })
            })
            .or_else(|| app.primary_monitor().ok().flatten()),
        Target::Display(info) => {
            let monitors = app.available_monitors().unwrap_or_default();
            let named = |m: &tauri::Monitor| {
                crate::displays::monitor_key(m).is_some_and(|key| key == info.name)
            };
            let placed = |m: &tauri::Monitor| {
                (m.position().x, m.position().y) == (info.x, info.y)
                    && (m.size().width, m.size().height) == (info.w, info.h)
            };
            let found = monitors.iter().find(|m| named(m) && placed(m));
            let found = found.or_else(|| monitors.iter().find(|m| named(m) || placed(m)));
            Some(found.cloned().ok_or(DISPLAY_GONE)?)
        }
        Target::Current => main.current_monitor().ok().flatten(),
    };

    // Window mode: pin the session to the window BEFORE the backdrop grab. Display mode:
    // clear any stale window target so the recording targets the display.
    match &target {
        Target::Window { hwnd, client, mon } => {
            if let Ok(session) = engine.session() {
                session.set_capture_window(
                    *hwnd as isize,
                    client.0,
                    client.1,
                    client.2,
                    client.3,
                    crate::session::MonitorInfo {
                        name: monitor
                            .as_ref()
                            .and_then(crate::displays::monitor_key)
                            .unwrap_or_default(),
                        x: mon.x,
                        y: mon.y,
                        w: mon.w,
                        h: mon.h,
                    },
                )?;
            }
        }
        other => {
            if let Ok(session) = engine.session() {
                let _ = session.set_monitor(match other {
                    Target::Display(info) => Some(info.clone()),
                    _ => monitor.as_ref().and_then(|m| {
                        crate::displays::monitor_key(m).map(|n| crate::session::MonitorInfo {
                            name: n,
                            x: m.position().x,
                            y: m.position().y,
                            w: m.size().width,
                            h: m.size().height,
                        })
                    }),
                });
            }
        }
    }
    // A window take has no region of its own: one left from an earlier take would draw its
    // border around nothing, while the window's own rect keeps the live panel clear of it.
    if let Target::Window { client, .. } = &target {
        if let Ok(mut slot) = border.region.lock() {
            *slot = None;
        }
        if let Ok(mut slot) = border.avoid_rect.lock() {
            *slot = Some((client.0, client.1, client.2 as i32, client.3 as i32));
        }
    } else if let Ok(mut slot) = border.avoid_rect.lock() {
        *slot = None;
    }
    if let Ok(mut slot) = border.origin.lock() {
        // Region-relative origin: the client rect for window capture, the monitor origin
        // for display capture.
        *slot = match &target {
            Target::Window { client, .. } => (client.0, client.1),
            _ => monitor
                .as_ref()
                .map_or((0, 0), |m| (m.position().x, m.position().y)),
        };
    }
    // Display targets record the monitor the overlay will cover. Not for a window target:
    // `set_monitor` clears the window pinned above, and the take would record the display.
    if !matches!(target, Target::Window { .. }) {
        if let Ok(session) = engine.session() {
            let info = monitor.as_ref().and_then(|m| {
                crate::displays::monitor_key(m).map(|n| crate::session::MonitorInfo {
                    name: n,
                    x: m.position().x,
                    y: m.position().y,
                    w: m.size().width,
                    h: m.size().height,
                })
            });
            let _ = session.set_monitor(info);
        }
    }

    // Hide the window and let DWM recompose without it before grabbing the clean desktop.
    let _ = main.hide();
    std::thread::sleep(std::time::Duration::from_millis(120));
    // A failed grab yields an empty backdrop (the selector still works, just without the
    // still). Only worth a line once the engine is actually up, an "engine-starting" retry
    // here isn't a failure. A blank selector was previously silent, so log the real cause.
    let backdrop = match engine.session() {
        Ok(session) => session.screenshot().unwrap_or_else(|e| {
            tracing::warn!("region selector backdrop screenshot failed: {e}");
            String::new()
        }),
        Err(_) => String::new(),
    };

    // Best-effort from here on: the window is currently hidden, so `show()` MUST run on
    // every path, bailing early with `?` would strand an invisible window.
    let _ = exclude_from_capture(&main);
    // The editor sits maximized, and an undecorated maximized window only covers the WORK
    // area (screen minus taskbar). Entering fullscreen straight from that state can leave
    // the window work-area sized: the backdrop screenshot (full monitor) gets squashed
    // upward, the taskbar stays uncovered, and every drawn selection lands offset from
    // where it looked. Unmaximize and pin the window to the monitor's true physical bounds
    // before going fullscreen.
    let _ = main.unmaximize();
    if let Some(m) = monitor.as_ref() {
        let _ = main.set_position(PhysicalPosition::new(m.position().x, m.position().y));
        let _ = main.set_size(PhysicalSize::new(m.size().width, m.size().height));
    }
    let _ = main.set_always_on_top(true);
    // macOS: no fullscreen Space; the window is laid over the display instead (see
    // `macos/window.rs`).
    #[cfg(target_os = "macos")]
    crate::mac_window::cover_display(&main, monitor.as_ref());
    #[cfg(not(target_os = "macos"))]
    let _ = main.set_fullscreen(true);
    let _ = main.show();
    let _ = main.set_focus();
    if let Ok(session) = engine.session() {
        session.invalidate_preview();
    }
    Ok(backdrop)
}

const DISPLAY_GONE: &str = "That display isn't connected any more. Choose what to record again.";

/// Logical sizes for the floating recording panel:
/// - `Mini` (`420x68`): docked control bar when Live Preview is off
/// - `Compact` (`420x316`): default live director's monitor + controls
/// - `Large` (`600x444`): expanded director's monitor
const PANEL_MINI_W: f64 = 420.0;
const PANEL_MINI_H: f64 = 68.0;
const PANEL_COMPACT_W: f64 = 420.0;
const PANEL_COMPACT_H: f64 = 316.0;
const PANEL_LARGE_W: f64 = 600.0;
const PANEL_LARGE_H: f64 = 444.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum PanelMode {
    Mini,
    Compact,
    Large,
}

impl PanelMode {
    fn resolve(mode: Option<&str>, large: Option<bool>) -> Self {
        match mode {
            Some("mini") => Self::Mini,
            Some("large") => Self::Large,
            Some("compact") => Self::Compact,
            _ => {
                if large.unwrap_or(false) {
                    Self::Large
                } else {
                    Self::Compact
                }
            }
        }
    }

    fn logical_size(self) -> (f64, f64) {
        match self {
            Self::Mini => (PANEL_MINI_W, PANEL_MINI_H),
            Self::Compact => (PANEL_COMPACT_W, PANEL_COMPACT_H),
            Self::Large => (PANEL_LARGE_W, PANEL_LARGE_H),
        }
    }
}

/// Editor window's normal (un-maximized) size and min size, mirroring `tauri.conf.json`.
/// `restore_editor` re-applies these when the editor returns so a later un-maximize lands
/// at a usable size rather than the panel's compact size.
const EDITOR_W: f64 = 1100.0;
const EDITOR_H: f64 = 720.0;
const EDITOR_MIN_W: f64 = 880.0;
const EDITOR_MIN_H: f64 = 560.0;

/// Breathing room (physical px) kept between the panel and the recorded region, so the panel
/// also clears the 3px border strips drawn just outside the region.
const REGION_PAD: i32 = 16;

/// Margin (logical px) kept between the floating panel and the monitor work-area edges.
const PANEL_MARGIN: f64 = 16.0;

/// An axis-aligned rect in virtual-desktop physical px: `(x, y, w, h)`.
type Rect = (i32, i32, i32, i32);

fn inflate((x, y, w, h): Rect, pad: i32) -> Rect {
    (x - pad, y - pad, w + 2 * pad, h + 2 * pad)
}

fn rects_overlap(a: Rect, b: Rect) -> bool {
    a.0 < b.0 + b.2 && b.0 < a.0 + a.2 && a.1 < b.1 + b.3 && b.1 < a.1 + a.3
}

/// The monitor's usable work area (excluding taskbar / Dock / menu bar) in virtual-desktop
/// physical px, falling back to full monitor bounds if the OS reports an empty work area.
fn monitor_work_rect(mon: &tauri::Monitor) -> Rect {
    let wa = mon.work_area();
    if wa.size.width > 0 && wa.size.height > 0 {
        (
            wa.position.x,
            wa.position.y,
            wa.size.width as i32,
            wa.size.height as i32,
        )
    } else {
        let (mp, ms) = (mon.position(), mon.size());
        (mp.x, mp.y, ms.width as i32, ms.height as i32)
    }
}

/// The pending capture region in virtual-desktop physical px (`None` = full screen).
fn region_virtual(border: &BorderState) -> Option<Rect> {
    let r = border.region.lock().ok().and_then(|r| *r)?;
    let (ox, oy) = border.origin.lock().map_or((0, 0), |o| *o);
    Some((ox + r.x as i32, oy + r.y as i32, r.w as i32, r.h as i32))
}

/// Any rect (recorded region or captured window) the floating panel should avoid overlapping.
fn panel_avoid_rect(border: &BorderState) -> Option<Rect> {
    region_virtual(border).or_else(|| border.avoid_rect.lock().ok().and_then(|r| *r))
}

/// The window's current on-screen rect, if it can be read.
fn window_rect(win: &tauri::WebviewWindow) -> Option<Rect> {
    let pos = win.outer_position().ok()?;
    let size = win.outer_size().ok()?;
    Some((pos.x, pos.y, size.width as i32, size.height as i32))
}

/// First clear spot inside `work` (corners first, then edge centers) where a `panel`-sized
/// window stays clear of `avoid`. `None` when every candidate overlaps; the caller then parks
/// at bottom-right anyway (`start_recording` minimizes an overlapping panel when capture
/// cannot exclude it).
fn pick_panel_spot(
    work: Rect,
    panel: (i32, i32),
    margin: i32,
    avoid: Option<Rect>,
) -> Option<(i32, i32)> {
    let (mx, my, mw, mh) = work;
    let (pw, ph) = panel;
    let max_x = (mx + mw - pw).max(mx);
    let max_y = (my + mh - ph).max(my);
    let clamp_pt = |(x, y): (i32, i32)| (x.clamp(mx, max_x), y.clamp(my, max_y));
    let left = mx + margin;
    let right = mx + mw - pw - margin;
    let top = my + margin;
    let bottom = my + mh - ph - margin;
    let mid_x = mx + (mw - pw) / 2;
    let mid_y = my + (mh - ph) / 2;
    let candidates = [
        clamp_pt((right, bottom)), // bottom-right
        clamp_pt((left, bottom)),  // bottom-left
        clamp_pt((right, top)),    // top-right
        clamp_pt((left, top)),     // top-left
        clamp_pt((mid_x, bottom)), // bottom-center
        clamp_pt((mid_x, top)),    // top-center
        clamp_pt((right, mid_y)),  // right-center
        clamp_pt((left, mid_y)),   // left-center
    ];
    let Some(r) = avoid else {
        return Some(candidates[0]);
    };
    let r = inflate(r, REGION_PAD);
    candidates
        .into_iter()
        .find(|&(px, py)| !rects_overlap((px, py, pw, ph), r))
}

/// Step 2, a region (or full screen) was confirmed: drop out of fullscreen and shrink the
/// window to the always-on-top recording panel (mini bar, compact monitor, or large monitor).
///
/// The panel is parked inside the monitor's work area at the first corner or edge center that
/// clears the recorded region or window. Capture exclusion alone is NOT enough on Windows 10:
/// an excluded window that overlaps the captured area is recorded as a solid BLACK rectangle,
/// so the panel must physically stay outside the region, here (initial park) and while
/// dragging (the WM_MOVING drag wall installed by `start_recording`, see `drag_wall.rs`).
/// When the region crowds out every spot we park bottom-right regardless; `start_recording`
/// minimizes the panel for the duration in that case. The min size is dropped to `Mini` so
/// switching sizes works smoothly; `restore_editor` puts it back.
#[tauri::command]
pub fn enter_stopbar(
    app: AppHandle,
    border: tauri::State<'_, BorderState>,
    mode: Option<String>,
    large: Option<bool>,
) -> Result<(), String> {
    let main = app.get_webview_window("main").ok_or("no main window")?;
    let (w, h) = PanelMode::resolve(mode.as_deref(), large).logical_size();
    main.set_fullscreen(false).map_err(|e| e.to_string())?;
    // The panel switches between fixed presets (`set_panel_size`); it can't be dragged to
    // arbitrary sizes or maximized.
    let _ = main.set_resizable(false);
    let _ = main.set_maximizable(false);
    main.set_min_size(Some(LogicalSize::new(PANEL_MINI_W, PANEL_MINI_H)))
        .map_err(|e| e.to_string())?;
    main.set_size(LogicalSize::new(w, h))
        .map_err(|e| e.to_string())?;
    main.set_always_on_top(true).map_err(|e| e.to_string())?;
    #[cfg(target_os = "macos")]
    crate::mac_window::panel(&main);
    if let Ok(Some(mon)) = main.current_monitor() {
        let scale = mon.scale_factor();
        let work = monitor_work_rect(&mon);
        let panel = ((w * scale).round() as i32, (h * scale).round() as i32);
        let margin = (PANEL_MARGIN * scale).round() as i32;
        let (x, y) = pick_panel_spot(work, panel, margin, panel_avoid_rect(&border)).unwrap_or((
            (work.0 + work.2 - panel.0 - margin)
                .clamp(work.0, (work.0 + work.2 - panel.0).max(work.0)),
            (work.1 + work.3 - panel.1 - margin)
                .clamp(work.1, (work.1 + work.3 - panel.1).max(work.1)),
        ));
        let _ = main.set_position(PhysicalPosition::new(x, y));
    }
    // The shrink changed the window's styles: re-arm its capture exclusion so the panel
    // can't be recorded as a black box (see `exclude_from_capture`).
    let _ = exclude_from_capture(&main);
    Ok(())
}

/// Switch the recording panel between `mini`, `compact`, and `large`. It grows away from
/// the screen edges it's nearest, keeps inside the monitor work area, and automatically
/// moves to another clear spot if expanding would overlap the recorded region or window.
#[tauri::command]
pub fn set_panel_size(
    app: AppHandle,
    border: tauri::State<'_, BorderState>,
    mode: Option<String>,
    large: Option<bool>,
) -> Result<(), String> {
    let main = app.get_webview_window("main").ok_or("no main window")?;
    let (w, h) = PanelMode::resolve(mode.as_deref(), large).logical_size();
    let _ = main.set_min_size(Some(LogicalSize::new(PANEL_MINI_W, PANEL_MINI_H)));
    let pos = main.outer_position();
    let size = main.outer_size();
    let mon = main.current_monitor();
    let (Ok(pos), Ok(size), Ok(Some(mon))) = (pos, size, mon) else {
        main.set_size(LogicalSize::new(w, h))
            .map_err(|e| e.to_string())?;
        let _ = exclude_from_capture(&main);
        return Ok(());
    };
    let scale = mon.scale_factor();
    let (nw, nh) = ((w * scale).round() as i32, (h * scale).round() as i32);
    let work = monitor_work_rect(&mon);
    let rect = (pos.x, pos.y, size.width as i32, size.height as i32);
    let mut spot = resize_anchored(rect, (nw, nh), work);
    if let Some(avoid) = panel_avoid_rect(&border) {
        let padded = inflate(avoid, REGION_PAD);
        if rects_overlap((spot.0, spot.1, nw, nh), padded) {
            let margin = (PANEL_MARGIN * scale).round() as i32;
            if let Some(clear) = pick_panel_spot(work, (nw, nh), margin, Some(avoid)) {
                spot = clear;
            }
        }
    }
    main.set_size(LogicalSize::new(w, h))
        .map_err(|e| e.to_string())?;
    main.set_position(PhysicalPosition::new(spot.0, spot.1))
        .map_err(|e| e.to_string())?;
    let _ = exclude_from_capture(&main);
    Ok(())
}

/// Where a window at `rect` (x, y, w, h) goes when resized to `size`: the edges nearest the
/// monitor's sides stay put, and the result is kept inside the monitor.
fn resize_anchored(rect: Rect, size: (i32, i32), monitor: Rect) -> (i32, i32) {
    let (x, y, w, h) = rect;
    let (nw, nh) = size;
    let (mx, my, mw, mh) = monitor;
    // Closer to the right edge than the left: keep the right edge where it is.
    let right = (mx + mw) - (x + w) < x - mx;
    let bottom = (my + mh) - (y + h) < y - my;
    let nx = if right { x + w - nw } else { x };
    let ny = if bottom { y + h - nh } else { y };
    (
        nx.clamp(mx, (mx + mw - nw).max(mx)),
        ny.clamp(my, (my + mh - nh).max(my)),
    )
}

/// Step 3, the user stopped: finish capture, restore the editor, and return the clip
/// summary so the editor can load it.
#[tauri::command]
pub async fn finish_recording(
    app: AppHandle,
    hotkey: tauri::State<'_, RecordingHotkey>,
    border: tauri::State<'_, BorderState>,
) -> Result<RecordingSummary, String> {
    drop_hotkey(&hotkey);
    drop_border(&border);
    drag_wall::remove(&app); // stop constraining panel drags now the recording is over
    let result = run_blocking(app.clone(), "stop recording", |s| s.stop_recording()).await;
    restore_editor(&app); // always, even if stop failed
    result
}

/// Abort the flow (Cancel / Esc): restore the editor without producing a clip.
#[tauri::command]
pub fn cancel_record_flow(
    app: AppHandle,
    hotkey: tauri::State<'_, RecordingHotkey>,
    border: tauri::State<'_, BorderState>,
) -> Result<(), String> {
    drop_hotkey(&hotkey);
    drop_border(&border);
    drag_wall::remove(&app);
    if let Ok(session) = app.state::<Engine>().session() {
        session.invalidate_preview();
        // Invalidate pending opens synchronously. A later overlay can supersede
        // this cleanup while the devices wind down on the blocking pool.
        let mic = session.request_mic();
        let camera = session.request_camera();
        let handle = app.clone();
        let _cleanup = tauri::async_runtime::spawn_blocking(move || {
            if let Ok(session) = handle.state::<Engine>().session() {
                let _ = session.set_mic_check(mic, false, None);
                let _ = session.set_camera_preview(camera, false);
            }
        });
    }
    restore_editor(&app);
    Ok(())
}

/// Show the recorded-region frame during the pre-record countdown. Reads the region from
/// `BorderState` (set by `set_region`) and raises the strips. Idempotent: a no-op when the
/// region is full-screen (`None`) or the strips are already up, so `start_recording`'s own
/// `show` doesn't fight it. Cleared by `cancel_record_flow` on a countdown abort.
#[tauri::command]
pub fn show_region_border(border: tauri::State<'_, BorderState>) -> Result<(), String> {
    let region = border.region.lock().ok().and_then(|r| *r);
    let (mx, my) = border.origin.lock().map_or((0, 0), |o| *o);
    if let (Some(r), Ok(mut slot)) = (region, border.border.lock()) {
        if slot.is_none() {
            *slot = RegionBorder::show(mx + r.x as i32, my + r.y as i32, r.w as i32, r.h as i32);
        }
    }
    Ok(())
}

/// Remove the recorded-region frame, if one is showing.
fn drop_border(border: &BorderState) {
    if let Ok(mut slot) = border.border.lock() {
        *slot = None;
    }
}

/// Stop the Ctrl+Shift+X watcher, if one is running.
fn drop_hotkey(hotkey: &RecordingHotkey) {
    if let Ok(mut slot) = hotkey.0.lock() {
        *slot = None;
    }
}

/// Set the capture region for the next recording (physical px); omit fields for full screen.
#[tauri::command]
pub fn set_region(
    engine: tauri::State<'_, Engine>,
    border: tauri::State<'_, BorderState>,
    x: Option<u32>,
    y: Option<u32>,
    w: Option<u32>,
    h: Option<u32>,
) -> Result<(), String> {
    let region = match (x, y, w, h) {
        (None, None, None, None) => None, // no fields → full screen
        (Some(x), Some(y), Some(w), Some(h)) => Some(CropRegion { x, y, w, h }),
        // A partial spec is a caller bug, don't silently fall back to full screen.
        _ => return Err("set_region: provide all of x, y, w, h, or none for full screen".into()),
    };
    // Validate against the target monitor first; only mirror an accepted region into the
    // border state, so a rejected rect can't leave a stale frame behind.
    engine.session()?.set_region(region)?;
    if let Ok(mut slot) = border.region.lock() {
        *slot = region;
    }
    Ok(())
}

/// Evenly spaced frame thumbnails (PNG data URLs) for the timeline filmstrip.
#[tauri::command]
pub async fn thumbnails(app: AppHandle, count: u32, width: u32) -> Result<Vec<String>, String> {
    run_blocking(app, "thumbnails", move |s| s.thumbnails(count, width)).await
}

/// Set the zoom multiplier (1.0 = no zoom) applied to the next recording.
#[tauri::command]
pub fn set_zoom_amount(engine: tauri::State<'_, Engine>, amount: f64) -> Result<(), String> {
    engine.session()?.set_zoom_amount(amount)
}

/// Rebind the two hotkeys that work while another app has the keyboard: `zoom` and `stop`,
/// written like `"Ctrl+Shift+Z"`. Applies at once, also mid-take.
#[tauri::command]
pub fn set_hotkeys(zoom: String, stop: String) -> Result<(), String> {
    let zoom = vuoom_input::Chord::parse(&zoom)?;
    let stop = vuoom_input::Chord::parse(&stop)?;
    vuoom_input::set_chords(zoom, stop)
}

/// Show or hide the recording panel's live picture (applies at once, also mid-take).
#[tauri::command]
pub fn set_live_preview(engine: tauri::State<'_, Engine>, on: bool) -> Result<(), String> {
    engine.session()?.set_live_preview(on)
}

/// Where exports and projects are saved until the user picks a folder: `Videos\Vuoom`.
#[tauri::command]
pub fn default_save_dir(app: AppHandle) -> Result<String, String> {
    let videos = app.path().video_dir().map_err(|e| e.to_string())?;
    Ok(videos.join("Vuoom").to_string_lossy().into_owned())
}

/// A path for `name.ext` in `dir` (created if missing) that no file uses yet: `name.ext`,
/// else `name (2).ext`, `name (3).ext` and so on, so saving straight to the folder never
/// overwrites an earlier export.
#[tauri::command]
pub async fn next_save_path(dir: String, name: String, ext: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("could not create {}: {e}", dir.display()))?;
        for n in 1..10_000 {
            let file = if n == 1 {
                format!("{name}.{ext}")
            } else {
                format!("{name} ({n}).{ext}")
            };
            let path = dir.join(file);
            if !path.exists() {
                return Ok(path.to_string_lossy().into_owned());
            }
        }
        Err("no free file name left in that folder".into())
    })
    .await
    .map_err(|e| format!("next save path: {e}"))?
}

/// Open `dir` in File Explorer, creating it first so a fresh default folder opens too.
#[tauri::command]
pub async fn open_folder(dir: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        std::fs::create_dir_all(&dir).map_err(|e| format!("could not create {dir}: {e}"))?;
        // Finder on a Mac, File Explorer on Windows.
        let opener = if cfg!(target_os = "macos") {
            "open"
        } else {
            "explorer"
        };
        std::process::Command::new(opener)
            .arg(&dir)
            .spawn()
            .map_err(|e| format!("could not open {dir}: {e}"))?;
        Ok(())
    })
    .await
    .map_err(|e| format!("open folder: {e}"))?
}

/// Show or hide the mouse cursor in the next recording.
#[tauri::command]
pub fn set_capture_cursor(
    engine: tauri::State<'_, Engine>,
    show: bool,
    smooth: Option<bool>,
) -> Result<(), String> {
    engine
        .session()?
        .set_capture_cursor(show, smooth.unwrap_or(false))
}

/// Turn the re-drawn pointer on (its look: size 0.5-3, smoothing in seconds, hide when
/// idle, color, opacity, shadow, and Vuoom's pointer, a dot or the user's picture) or off
/// (`null`). A picture that can't be read is refused.
#[tauri::command]
pub async fn set_cursor_style(app: AppHandle, style: Option<CursorStyle>) -> Result<(), String> {
    run_blocking(app, "cursor style", move |s| s.set_cursor_style(style)).await
}

/// Read a picture chosen as the pointer: its size and a small preview for the editor.
#[tauri::command]
pub async fn pointer_picture(app: AppHandle, path: String) -> Result<PointerPicture, String> {
    run_blocking(app, "pointer picture", move |s| s.pointer_picture(&path)).await
}

/// How clicks are shown: the animation, its color, size, speed and opacity.
#[tauri::command]
pub fn set_click_style(engine: tauri::State<'_, Engine>, style: ClickStyle) -> Result<(), String> {
    engine.session()?.set_click_style(style)
}

/// Microphones (default first) and whether system sound can be recorded.
#[tauri::command]
pub async fn list_audio_devices() -> Result<crate::audio::AudioDevices, String> {
    tauri::async_runtime::spawn_blocking(crate::audio::devices)
        .await
        .map_err(|e| format!("audio devices: {e}"))?
}

/// Choose the audio the next recording captures: the microphone (`mic_device` = endpoint
/// id, `None` = system default) and/or system sound.
#[tauri::command]
pub fn set_capture_audio(
    engine: tauri::State<'_, Engine>,
    mic: bool,
    mic_device: Option<String>,
    system: bool,
) -> Result<(), String> {
    engine.session()?.set_capture_audio(mic, mic_device, system)
}

/// Start or stop the microphone check that feeds the recording UI's level meter.
#[tauri::command]
pub async fn set_mic_check(app: AppHandle, on: bool, device: Option<String>) -> Result<(), String> {
    let request = app.state::<Engine>().session()?.request_mic();
    run_blocking(app, "mic check", move |s| {
        s.set_mic_check(request, on, device)
    })
    .await
}

/// Input levels since the last call, for the meters.
#[derive(Serialize)]
pub struct AudioLevels {
    pub mic: f32,
    pub system: f32,
}

/// Peak levels (0..1) since the last call, from the running take or the mic check. Async so
/// a poll that waits on a device opening never stalls the UI thread.
#[tauri::command]
pub async fn audio_levels(engine: tauri::State<'_, Engine>) -> Result<AudioLevels, String> {
    let (mic, system) = engine.session()?.audio_levels();
    Ok(AudioLevels { mic, system })
}

/// The loaded clip's track as it plays, as WAV bytes (an `ArrayBuffer` on the JS side), for
/// the timeline waveform and preview playback. Runs on a blocking thread: voice clean-up
/// of a long take can take seconds.
#[tauri::command]
pub async fn audio_track(app: AppHandle, kind: AudioKind) -> Result<tauri::ipc::Response, String> {
    let bytes = tauri::async_runtime::spawn_blocking(move || {
        app.state::<Engine>().session()?.audio_track_wav(kind)
    })
    .await
    .map_err(|e| format!("audio: {e}"))??;
    Ok(tauri::ipc::Response::new(bytes))
}

/// Set a recorded track's volume (linear, 0..4) and mute state.
#[tauri::command]
pub fn set_audio_track(
    engine: tauri::State<'_, Engine>,
    kind: AudioKind,
    gain: f32,
    muted: bool,
) -> Result<(), String> {
    engine.session()?.set_audio_track(kind, gain, muted)
}

/// Connected webcams.
#[tauri::command]
pub async fn list_cameras() -> Result<Vec<crate::camera::CameraDevice>, String> {
    tauri::async_runtime::spawn_blocking(crate::camera::devices)
        .await
        .map_err(|e| format!("camera: {e}"))?
}

/// Choose the webcam the next recording captures (`on` false: none; no `device`: the first).
#[tauri::command]
pub fn set_capture_camera(
    engine: tauri::State<'_, Engine>,
    on: bool,
    device: Option<String>,
) -> Result<(), String> {
    engine.session()?.set_capture_camera(on, device)
}

/// Open (or close) the chosen webcam for the recording UI's live bubble. Opening takes a
/// moment, so it runs on a blocking thread.
#[tauri::command]
pub async fn set_camera_preview(app: AppHandle, on: bool) -> Result<(), String> {
    let request = app.state::<Engine>().session()?.request_camera();
    tauri::async_runtime::spawn_blocking(move || {
        app.state::<Engine>()
            .session()?
            .set_camera_preview(request, on)
    })
    .await
    .map_err(|e| format!("camera: {e}"))?
}

/// The live bubble's latest frame as JPEG bytes (empty until the camera sends one).
#[tauri::command]
pub fn camera_preview_frame(
    engine: tauri::State<'_, Engine>,
) -> Result<tauri::ipc::Response, String> {
    let frame = engine.session()?.camera_preview_frame();
    Ok(tauri::ipc::Response::new(
        frame.map_or_else(Vec::new, |f| f.to_vec()),
    ))
}

/// Set how the webcam bubble looks: shown, corner, size, shape, mirror.
#[tauri::command]
pub fn set_camera_overlay(
    engine: tauri::State<'_, Engine>,
    overlay: CameraOverlay,
) -> Result<(), String> {
    engine.session()?.set_camera_overlay(overlay)
}

/// Turn a recorded track's voice clean-up (noise removal, even volume) on or off.
#[tauri::command]
pub fn set_audio_cleanup(
    engine: tauri::State<'_, Engine>,
    kind: AudioKind,
    denoise: bool,
    level: bool,
) -> Result<(), String> {
    engine.session()?.set_audio_cleanup(kind, denoise, level)
}

/// Cap the next recording's capture frame rate (10-120 fps).
#[tauri::command]
pub fn set_capture_fps(engine: tauri::State<'_, Engine>, fps: u32) -> Result<(), String> {
    engine.session()?.set_capture_fps(fps)
}

/// Update the active clip's persisted display title (supports undo & autosave).
#[tauri::command]
pub fn set_project_name(
    engine: tauri::State<'_, Engine>,
    name: String,
    quiet: Option<bool>,
) -> Result<Option<String>, String> {
    engine
        .session()?
        .set_project_name(&name, quiet.unwrap_or(false))
}

/// Update only the persisted display title in a closed `.vuoom` project bundle off the UI thread.
#[tauri::command]
pub async fn rename_project_bundle(
    app: AppHandle,
    dir: String,
    name: String,
) -> Result<Option<String>, String> {
    run_blocking(app, "rename bundle", move |s| {
        s.rename_project_bundle(std::path::Path::new(&dir), &name)
    })
    .await
}

/// Save the current recording as a `.vuoom` bundle (manifest + frames) at `dir`.
#[tauri::command]
pub async fn save_project_bundle(app: AppHandle, dir: String) -> Result<(), String> {
    run_blocking(app, "save bundle", move |s| {
        s.save_bundle(std::path::Path::new(&dir))
    })
    .await
}

/// Open a `.vuoom` bundle and rehydrate the editor; returns a summary like `finish_recording`.
#[tauri::command]
pub async fn open_project_bundle(app: AppHandle, dir: String) -> Result<RecordingSummary, String> {
    run_blocking(app, "open bundle", move |s| {
        s.open_bundle(std::path::Path::new(&dir))
    })
    .await
}

/// Duration (s) of a recoverable session left by a crash/close, if one exists.
#[tauri::command]
pub async fn check_recovery(app: AppHandle) -> Result<Option<f64>, String> {
    run_blocking(app, "check recovery", |s| Ok(s.recovery_available())).await
}

/// Length (s) of an earlier take the next recording would delete although it was never
/// saved or exported, so the UI can ask first.
#[tauri::command]
pub async fn take_at_risk(app: AppHandle, add: Option<bool>) -> Result<Option<f64>, String> {
    run_blocking(app, "take at risk", move |s| Ok(s.take_at_risk(add))).await
}

/// Reload the recoverable session into the editor.
#[tauri::command]
pub async fn recover_session(app: AppHandle) -> Result<RecordingSummary, String> {
    run_blocking(app, "recover session", |s| s.recover_session()).await
}

/// Bytes held in the recovery store plus how many sessions those bytes back.
#[derive(Clone, Copy, Serialize)]
pub struct RecoveryStorage {
    bytes: u64,
    sessions: usize,
}

/// Report the recovery store's disk usage for the storage readout.
#[tauri::command]
pub async fn recovery_storage(app: AppHandle) -> Result<RecoveryStorage, String> {
    run_blocking(app, "recovery storage", |s| {
        let (bytes, sessions) = s.recovery_storage();
        Ok(RecoveryStorage { bytes, sessions })
    })
    .await
}

/// Delete saved recovery data (except the currently-loaded clip's store); returns bytes freed.
#[tauri::command]
pub async fn clear_recovery_storage(app: AppHandle) -> Result<u64, String> {
    run_blocking(app, "clear recovery", |s| s.clear_recovery_storage()).await
}

// ── Recording / preview / export ──────────────────────────────────────────────

/// How the webview reaches the live preview stream: the localhost port plus the per-session
/// auth token it must include in the WS URL path (`ws://127.0.0.1:{port}/ws/{token}`). The
/// token gates the socket so no other local process can read the user's screen preview.
#[derive(Clone, Serialize)]
pub struct PreviewConn {
    pub port: u16,
    pub token: String,
}

/// The localhost port + auth token the webview connects with for the live preview stream.
#[tauri::command]
pub fn preview_port(engine: tauri::State<'_, Engine>) -> Result<PreviewConn, String> {
    let session = engine.session()?;
    Ok(PreviewConn {
        port: session.preview_port(),
        token: session.preview_token(),
    })
}

/// One-shot engine health snapshot, queried by the frontend right after boot.
///
/// `gpu: false` means the compositor failed to initialize (no adapter, driver failure):
/// preview and export won't work, though recording to disk still does. Surfacing this up
/// front lets the UI warn once instead of every seek/export failing with a cryptic string.
#[derive(Clone, Copy, Serialize)]
pub struct EngineHealth {
    pub gpu: bool,
}

/// A plain-text report for bug reports (see `diagnostics`), built on this PC. The UI puts
/// it on the clipboard when the user asks; nothing is sent.
#[tauri::command]
pub async fn diagnostics(app: AppHandle) -> String {
    tauri::async_runtime::spawn_blocking(move || {
        let gpu = match app.state::<Engine>().session() {
            Ok(session) => session.gpu_summary(),
            Err(e) => format!("unknown, the engine isn't running ({e})"),
        };
        let version = app.package_info().version.to_string();
        crate::diagnostics::report(&version, &gpu, &crate::log_dir(&app))
    })
    .await
    .unwrap_or_else(|e| format!("diagnostics failed: {e}"))
}

/// The folder holding Vuoom's daily log files.
#[tauri::command]
pub fn log_folder(app: AppHandle) -> String {
    crate::visible_log_dir(&app).display().to_string()
}

/// Whether the previous run ended without a normal exit (true once per launch).
#[tauri::command]
pub fn last_run_cut_short(last: tauri::State<'_, crate::diagnostics::LastRun>) -> bool {
    last.take_cut_short()
}

/// Called just before an update relaunches the app, which skips the normal exit path, so
/// the next launch doesn't mistake the restart for a crash.
#[tauri::command]
pub fn mark_clean_exit(app: AppHandle) {
    crate::diagnostics::end_run(&crate::log_dir(&app));
}

#[tauri::command]
pub fn engine_health(engine: tauri::State<'_, Engine>) -> Result<EngineHealth, String> {
    Ok(EngineHealth {
        gpu: engine.session()?.has_gpu(),
    })
}

/// Settle time (ms) after minimizing the panel, so DWM recomposes without it before the
/// first captured frame. Same trick as `enter_overlay`'s hide-before-grab.
const PANEL_HIDE_SETTLE_MS: u64 = 120;

/// Begin capturing the primary display + global input, and arm the global
/// Ctrl+Shift+X stop hotkey for the duration of the recording.
#[tauri::command]
pub async fn start_recording(
    app: AppHandle,
    engine: tauri::State<'_, Engine>,
    hotkey: tauri::State<'_, RecordingHotkey>,
    border: tauri::State<'_, BorderState>,
) -> Result<(), String> {
    let region = border.region.lock().ok().and_then(|r| *r);
    let (mx, my) = border.origin.lock().map_or((0, 0), |o| *o);
    // Can the panel stay on screen over the recorded area? Yes when the capture keeps it out
    // of the frames: Desktop Duplication (displays) and window capture both do, on Windows 10
    // as well as 11, so the panel and its live preview stay put wherever the user parks
    // them. Otherwise (a display only WGC can record: on Windows 10 an excluded window is
    // recorded as a black box) it has to stay out of the region, as below.
    let session = engine.session()?;
    let panel_free = session.capture_hides_panel();
    // Get the panel out of the captured area BEFORE capture starts, never after: minimizing
    // once recording runs would record the panel in the opening frames and make the take
    // jump. Minimize first + a short DWM settle makes frame 0 clean.
    if let Some(main) = app.get_webview_window("main").filter(|_| !panel_free) {
        let covered = match region {
            None => true,
            Some(r) => {
                let rect = inflate(
                    (mx + r.x as i32, my + r.y as i32, r.w as i32, r.h as i32),
                    REGION_PAD,
                );
                match window_rect(&main) {
                    Some(p) => rects_overlap(p, rect),
                    None => true,
                }
            }
        };
        if covered {
            let _ = main.minimize();
            std::thread::sleep(std::time::Duration::from_millis(PANEL_HIDE_SETTLE_MS));
        }
    }
    // Re-arm the panel's capture exclusion right before the first frame (see
    // `exclude_from_capture`): the countdown and any style change since `enter_stopbar`
    // could otherwise leave it recorded as a black box.
    if let Some(main) = app.get_webview_window("main") {
        let _ = exclude_from_capture(&main);
    }
    let panel = app.clone();
    run_blocking(app.clone(), "record", move |s| {
        s.start_with_notice(move |message| {
            let _ = panel.emit("capture-trouble", message);
        })
    })
    .await?;
    // The probe said the panel could stay, but the capture fell back to WGC after all: get
    // it out of the way now rather than leave a black box in the take.
    let panel_free = panel_free && session.recording_hides_panel();
    if !panel_free {
        let main = app.get_webview_window("main");
        if let Some(main) = main.filter(|w| !w.is_minimized().unwrap_or(false)) {
            let covered = region.is_none_or(|r| {
                let rect = (mx + r.x as i32, my + r.y as i32, r.w as i32, r.h as i32);
                window_rect(&main).is_none_or(|p| rects_overlap(p, inflate(rect, REGION_PAD)))
            });
            if covered {
                let _ = main.minimize();
            }
        }
    }
    // Frame the recorded region so the user always sees what's being captured. The strips
    // sit outside the crop (that is why they never land in the recording, NOT because
    // exclusion reveals what's behind them). Idempotent with `show_region_border`, which
    // the countdown may already have raised, only create the strips if they aren't up yet.
    // Full-screen recordings skip the frame, the screen edge is the region.
    if let (Some(r), Ok(mut slot)) = (region, border.border.lock()) {
        if slot.is_none() {
            *slot = RegionBorder::show(mx + r.x as i32, my + r.y as i32, r.w as i32, r.h as i32);
        }
    }
    // When the panel must stay out of the captured area, keep it out while it's dragged too:
    // the WM_MOVING drag wall makes it slide along the region's edge instead of crossing it.
    // Full-screen recordings have nothing to slide against.
    if let Some(r) = region.filter(|_| !panel_free) {
        let forbidden = inflate(
            (mx + r.x as i32, my + r.y as i32, r.w as i32, r.h as i32),
            REGION_PAD,
        );
        drag_wall::install(&app, forbidden);
    }
    if let Ok(mut slot) = hotkey.0.lock() {
        *slot = Some(StopHotkey::watch(app));
    }
    Ok(())
}

/// What the OS lets Vuoom do, for the setup card. Windows asks for nothing.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Permissions {
    /// Screen Recording (macOS): needed for any take, and for system sound.
    pub screen: bool,
    /// Screen Recording is switched on in System Settings, but this run started without it.
    /// macOS only hands it to a fresh process, so Vuoom has to restart to use it.
    pub screen_needs_restart: bool,
    /// Accessibility (macOS): lets auto zoom see clicks and keys, and lets the hotkeys stop
    /// at Vuoom instead of reaching the recorded app. It covers Input Monitoring too.
    pub accessibility: bool,
    /// Input Monitoring (macOS): clicks and keys without Accessibility (the hotkeys then
    /// also reach the recorded app). Not asked for; reported for diagnostics.
    pub input: bool,
}

/// Which permissions Vuoom has now.
#[tauri::command]
pub async fn permissions() -> Result<Permissions, String> {
    tauri::async_runtime::spawn_blocking(os_permissions)
        .await
        .map_err(|e| e.to_string())
}

/// The argument that makes a second copy of Vuoom answer "may I record the screen?" with
/// its exit code and nothing else (see [`screen_access_fresh`]).
#[cfg(target_os = "macos")]
pub const PROBE_SCREEN_ARG: &str = "--probe-screen-access";

/// Whether Screen Recording is on in System Settings right now. A running process keeps
/// the answer it got at launch, so a fresh copy of Vuoom is asked instead: it has the same
/// identity to macOS, and exits before it opens anything.
#[cfg(target_os = "macos")]
fn screen_access_fresh() -> bool {
    use std::process::{Command, Stdio};
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    Command::new(exe)
        .arg(PROBE_SCREEN_ARG)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(target_os = "macos")]
fn os_permissions() -> Permissions {
    let accessibility = vuoom_input::mac::accessibility_trusted(false);
    let screen = vuoom_capture::screen_access();
    Permissions {
        screen,
        screen_needs_restart: !screen && screen_access_fresh(),
        accessibility,
        input: accessibility || vuoom_input::mac::input_monitoring_granted(false),
    }
}

#[cfg(not(target_os = "macos"))]
fn os_permissions() -> Permissions {
    Permissions {
        screen: true,
        screen_needs_restart: false,
        accessibility: true,
        input: true,
    }
}

/// Ask for a permission (`screen`, `accessibility`, `input`, `microphone`, `camera`): the
/// system prompt where macOS still shows one, and the matching System Settings pane. For
/// `screen` and `accessibility` the main window is told (`permissions-changed`) the moment
/// the switch is turned on, so the setup card updates while the user is still in Settings.
#[tauri::command]
pub async fn request_permission(app: AppHandle, kind: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || os_request_permission(&app, &kind))
        .await
        .map_err(|e| e.to_string())?
}

/// Drop what macOS remembers about one of Vuoom's permissions, so the next request starts
/// clean. A build that isn't signed with a Developer ID is a new app to macOS after every
/// update: the switch in System Settings stays on but belongs to the old build, and turning
/// it off and on again changes nothing. Only called for a permission Vuoom doesn't have, so
/// there is nothing working to lose.
#[cfg(target_os = "macos")]
fn forget_stale_grant(app: &AppHandle, service: &str) {
    let id = app.config().identifier.clone();
    match std::process::Command::new("/usr/bin/tccutil")
        .args(["reset", service, &id])
        .output()
    {
        Ok(out) if out.status.success() => {
            tracing::info!(service, "cleared any stale permission record");
        }
        Ok(out) => tracing::warn!(
            service,
            "tccutil reset failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ),
        Err(e) => tracing::warn!(service, "could not run tccutil: {e}"),
    }
}

/// One watcher per permission at a time: a second click on "Turn on" must not stack polls.
#[cfg(target_os = "macos")]
static WATCHING_SCREEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
#[cfg(target_os = "macos")]
static WATCHING_ACCESSIBILITY: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// After a request, wait (a few minutes at most) for the user to flip the switch in System
/// Settings, then tell the main window. With `come_back`, Vuoom also returns to the front:
/// right for Accessibility, which works at once. Not for Screen Recording, where macOS
/// shows its own "Quit & Reopen" dialog that must not be covered.
#[cfg(target_os = "macos")]
fn watch_for_grant(
    app: &AppHandle,
    busy: &'static std::sync::atomic::AtomicBool,
    granted: fn() -> bool,
    every: std::time::Duration,
    come_back: bool,
) {
    use std::sync::atomic::Ordering;
    if busy.swap(true, Ordering::SeqCst) {
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(300);
        while std::time::Instant::now() < deadline {
            std::thread::sleep(every);
            if granted() {
                let _ = app.emit("permissions-changed", ());
                if come_back {
                    if let Some(w) = app.get_webview_window("main") {
                        let _ = w.unminimize();
                        let _ = w.show();
                        let _ = w.set_focus();
                    }
                }
                break;
            }
        }
        busy.store(false, Ordering::SeqCst);
    });
}

#[cfg(target_os = "macos")]
fn os_request_permission(app: &AppHandle, kind: &str) -> Result<(), String> {
    use std::time::Duration;
    let pane = match kind {
        "screen" => {
            // Already on (this run, or only a restart away): nothing to ask, and above all
            // nothing to reset.
            if vuoom_capture::screen_access() || screen_access_fresh() {
                return Ok(());
            }
            forget_stale_grant(app, "ScreenCapture");
            if vuoom_capture::request_screen_access() {
                return Ok(());
            }
            watch_for_grant(
                app,
                &WATCHING_SCREEN,
                screen_access_fresh,
                Duration::from_millis(1000),
                false,
            );
            "Privacy_ScreenCapture"
        }
        "accessibility" => {
            if vuoom_input::mac::accessibility_trusted(false) {
                return Ok(());
            }
            forget_stale_grant(app, "Accessibility");
            if vuoom_input::mac::accessibility_trusted(true) {
                return Ok(());
            }
            watch_for_grant(
                app,
                &WATCHING_ACCESSIBILITY,
                || vuoom_input::mac::accessibility_trusted(false),
                Duration::from_millis(400),
                true,
            );
            "Privacy_Accessibility"
        }
        "input" => {
            if vuoom_input::mac::input_monitoring_granted(true) {
                return Ok(());
            }
            "Privacy_ListenEvent"
        }
        "microphone" => "Privacy_Microphone",
        "camera" => "Privacy_Camera",
        other => return Err(format!("unknown permission {other}")),
    };
    let url = format!("x-apple.systempreferences:com.apple.preference.security?{pane}");
    std::process::Command::new("open")
        .arg(url)
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[cfg(not(target_os = "macos"))]
fn os_request_permission(_app: &AppHandle, _kind: &str) -> Result<(), String> {
    Ok(())
}

/// Pause / resume the running recording (the paused span becomes a cut).
#[tauri::command]
pub async fn set_record_paused(app: AppHandle, paused: bool) -> Result<(), String> {
    run_blocking(app, "pause", move |s| s.set_record_paused(paused)).await
}

/// Composite the frame at time `t` (seconds) and push it to the preview, at most
/// `max_width` pixels wide (how wide the stage shows it; omitted = full size).
#[tauri::command]
pub async fn seek(
    app: AppHandle,
    t: f64,
    max_width: Option<u32>,
    uncropped: Option<bool>,
) -> Result<Option<[f64; 4]>, String> {
    let seek_gen = app.state::<Engine>().session()?.bump_seek_gen();
    let uncropped = uncropped.unwrap_or(false);
    run_blocking(app, "seek", move |s| {
        let view = s.seek_with_gen(t, max_width, uncropped, seek_gen)?;
        Ok(view.map(|v| [v.sx, v.sy, v.ox, v.oy]))
    })
    .await
}

/// Payload for the `export-progress` event the export panel listens to.
#[derive(Clone, Copy, Serialize)]
struct ExportProgress {
    done: u32,
    total: u32,
}

/// Export the recording to an optimized GIF at `path`, emitting `export-progress`
/// events as frames composite and the encode completes.
#[tauri::command]
pub async fn export_gif(
    app: AppHandle,
    path: String,
    fps: u32,
    width: Option<u32>,
    quality: u8,
    dither: Option<bool>,
) -> Result<String, String> {
    let dither = dither.unwrap_or(true);
    let emitter = app.clone();
    run_blocking(app, "gif export", move |s| {
        s.export_gif(path, fps, width, quality, dither, &|done, total| {
            let _ = emitter.emit("export-progress", ExportProgress { done, total });
        })
    })
    .await
}

/// Export the recording to an H.264 MP4 at `path`, emitting `export-progress` events.
/// Returns where the file is: beside `path` under a free name if `path` couldn't be replaced.
#[tauri::command]
pub async fn export_mp4(
    app: AppHandle,
    path: String,
    fps: u32,
    width: Option<u32>,
    quality: u8,
    audio: Option<bool>,
) -> Result<String, String> {
    let audio = audio.unwrap_or(true);
    let emitter = app.clone();
    run_blocking(app, "mp4 export", move |s| {
        s.export_mp4(path, fps, width, quality, audio, &|done, total| {
            let _ = emitter.emit("export-progress", ExportProgress { done, total });
        })
    })
    .await
}

/// Export the recording to an animated WebP at `path`, emitting `export-progress` events.
#[tauri::command]
pub async fn export_webp(
    app: AppHandle,
    path: String,
    fps: u32,
    width: Option<u32>,
    quality: u8,
    lossless: Option<bool>,
) -> Result<String, String> {
    let lossless = lossless.unwrap_or(false);
    let emitter = app.clone();
    run_blocking(app, "webp export", move |s| {
        s.export_webp(path, fps, width, quality, lossless, &|done, total| {
            let _ = emitter.emit("export-progress", ExportProgress { done, total });
        })
    })
    .await
}

/// Abort an in-flight GIF/MP4 export. The export loop bails at its next frame check with an
/// `"export cancelled"` error and deletes its partial output file. A no-op if nothing is
/// exporting (the flag resets when the next export starts).
#[tauri::command]
pub async fn cancel_export(engine: tauri::State<'_, Engine>) -> Result<(), String> {
    engine.session()?.cancel_export();
    Ok(())
}

// ── Captions ─────────────────────────────────────────────────────────────────────

/// Whether captions can run on this computer, and whether the speech model is already
/// downloaded (if not, the first "Generate captions" fetches `model_bytes` first).
#[derive(Serialize)]
pub struct CaptionsStatus {
    supported: bool,
    model_ready: bool,
    model_bytes: u64,
}

#[tauri::command]
pub fn captions_status(app: AppHandle) -> Result<CaptionsStatus, String> {
    let model = crate::captions::model_path(&app)?;
    Ok(CaptionsStatus {
        supported: vuoom_captions::cpu_supported(),
        model_ready: crate::captions::model_ready(&model),
        model_bytes: vuoom_captions::MODEL.bytes,
    })
}

/// Payload of the `captions-progress` event: `step` is `"download"` (bytes of the speech
/// model) or `"listen"` (percent of the recording heard).
#[derive(Clone, Copy, Serialize)]
struct CaptionsProgress {
    step: &'static str,
    done: u64,
    total: u64,
}

fn captions_progress(app: &AppHandle, step: &'static str, done: u64, total: u64) {
    let _ = app.emit("captions-progress", CaptionsProgress { step, done, total });
}

/// Make captions from the clip's narration: download the speech model the first time, then
/// transcribe on a blocking thread, emitting `captions-progress` along the way. `language`
/// is an ISO 639-1 code, or `"auto"`/none to detect it. Replaces the clip's captions.
#[tauri::command]
pub async fn generate_captions(
    app: AppHandle,
    language: Option<String>,
) -> Result<Vec<Caption>, String> {
    let job = app.state::<Engine>().session()?.captions_begin()?;
    let model = crate::captions::model_path(&app)?;
    if !crate::captions::model_ready(&model) {
        let emitter = app.clone();
        let progress = move |done, total| captions_progress(&emitter, "download", done, total);
        crate::captions::download(&model, &job.cancel, progress).await?;
    }
    tauri::async_runtime::spawn_blocking(move || {
        let emitter = app.clone();
        let progress = move |p: i32| {
            let done = u64::try_from(p.clamp(0, 100)).unwrap_or(0);
            captions_progress(&emitter, "listen", done, 100);
        };
        app.state::<Engine>()
            .session()?
            .generate_captions(&model, language, progress, job)
    })
    .await
    .map_err(|e| format!("captions: {e}"))?
}

/// Stop a caption download or transcription (it then fails with `"cancelled"`).
#[tauri::command]
pub fn cancel_captions(engine: tauri::State<'_, Engine>) -> Result<(), String> {
    engine.session()?.cancel_captions();
    Ok(())
}

/// Add a caption at source time `t`; returns its id.
#[tauri::command]
pub fn add_caption(engine: tauri::State<'_, Engine>, t: f64, text: String) -> Result<u32, String> {
    engine.session()?.add_caption(t, text)
}

#[tauri::command]
pub fn set_caption_text(
    engine: tauri::State<'_, Engine>,
    id: u32,
    text: String,
) -> Result<(), String> {
    engine.session()?.set_caption_text(id, text)
}

/// Move or resize a caption (source seconds).
#[tauri::command]
pub fn set_caption_range(
    engine: tauri::State<'_, Engine>,
    id: u32,
    start: f64,
    end: f64,
) -> Result<(), String> {
    engine.session()?.set_caption_range(id, start, end)
}

#[tauri::command]
pub fn delete_caption(engine: tauri::State<'_, Engine>, id: u32) -> Result<(), String> {
    engine.session()?.delete_caption(id)
}

#[tauri::command]
pub fn clear_captions(engine: tauri::State<'_, Engine>) -> Result<(), String> {
    engine.session()?.clear_captions()
}

/// Set how captions look (shown, size, top or bottom).
#[tauri::command]
pub fn set_caption_style(
    engine: tauri::State<'_, Engine>,
    style: CaptionStyle,
) -> Result<(), String> {
    engine.session()?.set_caption_style(style)
}

/// Save the captions as an `.srt` file timed to the exported video.
#[tauri::command]
pub async fn export_srt(app: AppHandle, path: String) -> Result<(), String> {
    run_blocking(app, "srt export", move |s| {
        s.export_srt(std::path::Path::new(&path))
    })
    .await
}

/// Estimate the export size in bytes for the given settings (sample-and-extrapolate).
#[tauri::command]
pub async fn estimate_gif(
    app: AppHandle,
    fps: u32,
    width: Option<u32>,
    quality: u8,
    dither: Option<bool>,
) -> Result<u64, String> {
    let dither = dither.unwrap_or(true);
    run_blocking(app, "gif estimate", move |s| {
        s.estimate_gif(fps, width, quality, dither)
    })
    .await
}

/// Estimate the animated WebP export size in bytes for the given settings.
#[tauri::command]
pub async fn estimate_webp(
    app: AppHandle,
    fps: u32,
    width: Option<u32>,
    quality: u8,
    lossless: Option<bool>,
) -> Result<u64, String> {
    let lossless = lossless.unwrap_or(false);
    run_blocking(app, "webp estimate", move |s| {
        s.estimate_webp(fps, width, quality, lossless)
    })
    .await
}

/// Put an exported file (GIF or MP4) on the clipboard as CF_HDROP, so pasting into Slack /
/// Discord / a GitHub comment uploads the actual file.
#[tauri::command]
pub fn copy_export_to_clipboard(path: String) -> Result<(), String> {
    copy_file_to_clipboard(&path)
}

// ── Timeline edits ─────────────────────────────────────────────────────────────

/// Set the trim range in seconds (full range clears the trim).
#[tauri::command]
pub fn set_trim(engine: tauri::State<'_, Engine>, start: f64, end: f64) -> Result<(), String> {
    engine.session()?.set_trim(start, end)
}

/// Detect idle stretches and mark them to play at `factor`×; returns the regions.
#[tauri::command]
pub async fn auto_speed(app: AppHandle, factor: f64) -> Result<Vec<SpeedRegion>, String> {
    run_blocking(app, "auto speed", move |s| s.auto_speed(factor)).await
}

/// Remove all speed regions.
#[tauri::command]
pub fn clear_speed(engine: tauri::State<'_, Engine>) -> Result<(), String> {
    engine.session()?.clear_speed()
}

/// Manually mark `[start, end]` to play at `factor`×; returns the updated region list.
#[tauri::command]
pub fn add_speed(
    engine: tauri::State<'_, Engine>,
    start: f64,
    end: f64,
    factor: f64,
) -> Result<Vec<SpeedRegion>, String> {
    engine.session()?.add_speed_region(start, end, factor)
}

/// Retime / re-level the speed region at `index`; returns the updated region list.
#[tauri::command]
pub fn update_speed(
    engine: tauri::State<'_, Engine>,
    index: usize,
    start: f64,
    end: f64,
    factor: f64,
) -> Result<Vec<SpeedRegion>, String> {
    engine
        .session()?
        .update_speed_region(index, start, end, factor)
}

/// Delete the speed region at `index`; returns the updated region list.
#[tauri::command]
pub fn delete_speed(
    engine: tauri::State<'_, Engine>,
    index: usize,
) -> Result<Vec<SpeedRegion>, String> {
    engine.session()?.delete_speed_region(index)
}

/// Remove `[start, end]` from the output entirely; returns the updated cut list.
#[tauri::command]
pub fn add_cut(
    engine: tauri::State<'_, Engine>,
    start: f64,
    end: f64,
) -> Result<Vec<Trim>, String> {
    engine.session()?.add_cut(start, end)
}

/// Retime the cut at `index`; returns the updated cut list.
#[tauri::command]
pub fn update_cut(
    engine: tauri::State<'_, Engine>,
    index: usize,
    start: f64,
    end: f64,
) -> Result<Vec<Trim>, String> {
    engine.session()?.update_cut(index, start, end)
}

/// Restore the cut at `index`; returns the updated cut list.
#[tauri::command]
pub fn delete_cut(engine: tauri::State<'_, Engine>, index: usize) -> Result<Vec<Trim>, String> {
    engine.session()?.delete_cut(index)
}

/// Insert a manual zoom segment at time `t`; returns the updated segment list.
#[tauri::command]
pub async fn add_zoom(app: AppHandle, t: f64) -> Result<Vec<ZoomKeyframe>, String> {
    run_blocking(app, "add zoom", move |s| s.add_zoom(t)).await
}

/// Insert a zoom at time `t` aimed at the normalized point (`x`, `y`) at `amount` (the zoom
/// tool); returns the updated segment list.
#[tauri::command]
pub async fn add_zoom_aimed(
    app: AppHandle,
    t: f64,
    x: f64,
    y: f64,
    amount: f64,
) -> Result<Vec<ZoomKeyframe>, String> {
    run_blocking(app, "add zoom aimed", move |s| {
        s.add_zoom_aimed(t, x, y, amount)
    })
    .await
}

/// Retime / re-level the zoom segment at `index`; returns the updated segment list.
#[tauri::command]
pub async fn update_zoom(
    app: AppHandle,
    index: usize,
    start: f64,
    end: f64,
    amount: f64,
) -> Result<Vec<ZoomKeyframe>, String> {
    run_blocking(app, "update zoom", move |s| {
        s.update_zoom(index, start, end, amount)
    })
    .await
}

/// Set a zoom segment's focus: pass `x` + `y` (normalized) to hold a fixed point, or
/// omit both to follow the cursor. Returns the updated segment list.
#[tauri::command]
pub async fn set_zoom_focus(
    app: AppHandle,
    index: usize,
    x: Option<f64>,
    y: Option<f64>,
) -> Result<Vec<ZoomKeyframe>, String> {
    let focus = match (x, y) {
        (Some(x), Some(y)) => Some((x, y)),
        _ => None,
    };
    run_blocking(app, "set zoom focus", move |s| {
        s.set_zoom_focus(index, focus)
    })
    .await
}

/// Set a zoom segment's easing "feel": `style` is one of `"smooth"` (default), `"snappy"`,
/// or `"slow"` (case-insensitive). Returns the updated segment list. Also the backend for
/// the MCP `set_zoom_style` control command.
#[tauri::command]
pub async fn set_zoom_style(
    app: AppHandle,
    index: usize,
    style: String,
) -> Result<Vec<ZoomKeyframe>, String> {
    let style =
        ZoomStyle::from_label(&style).ok_or_else(|| format!("unknown zoom style: {style}"))?;
    run_blocking(app, "set zoom style", move |s| {
        s.set_zoom_style(index, style)
    })
    .await
}

/// Remove every zoom segment; returns the (empty) segment list.
#[tauri::command]
pub async fn clear_zooms(app: AppHandle) -> Result<Vec<ZoomKeyframe>, String> {
    run_blocking(app, "clear zooms", |s| s.clear_zooms()).await
}

/// Delete the zoom segment at `index`; returns the updated segment list.
#[tauri::command]
pub async fn delete_zoom(app: AppHandle, index: usize) -> Result<Vec<ZoomKeyframe>, String> {
    run_blocking(app, "delete zoom", move |s| s.delete_zoom(index)).await
}

/// Add a text label at normalized `(x, y)` from time `t`.
#[tauri::command]
pub fn add_text(
    engine: tauri::State<'_, Engine>,
    text: String,
    x: f64,
    y: f64,
    t: f64,
) -> Result<u32, String> {
    engine.session()?.add_text(text, x, y, t)
}

/// Add an arrow between normalized points from time `t`.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub fn add_arrow(
    engine: tauri::State<'_, Engine>,
    fx: f64,
    fy: f64,
    tx: f64,
    ty: f64,
    t: f64,
    color: Option<Color>,
    thickness: Option<f32>,
) -> Result<u32, String> {
    engine
        .session()?
        .add_arrow(fx, fy, tx, ty, t, color, thickness)
}

/// Add a pen stroke through normalized points, in `color` and `thickness` (a fraction of
/// the output height), from time `t`.
#[tauri::command]
pub fn add_stroke(
    engine: tauri::State<'_, Engine>,
    points: Vec<[f64; 2]>,
    color: Color,
    thickness: f32,
    t: f64,
) -> Result<u32, String> {
    engine.session()?.add_stroke(&points, color, thickness, t)
}

/// Add a spotlight (everything outside the normalized rect is dimmed) from time `t`.
#[tauri::command]
pub fn add_spotlight(
    engine: tauri::State<'_, Engine>,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    t: f64,
) -> Result<u32, String> {
    engine.session()?.add_spotlight(x, y, w, h, t)
}

/// Add a highlight box (normalized rect) from time `t`.
#[tauri::command]
pub fn add_box(
    engine: tauri::State<'_, Engine>,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    t: f64,
) -> Result<u32, String> {
    engine.session()?.add_box(x, y, w, h, t)
}

/// Add an ellipse highlight inscribed in the normalized rect from time `t`.
#[tauri::command]
pub fn add_ellipse(
    engine: tauri::State<'_, Engine>,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    t: f64,
) -> Result<u32, String> {
    engine.session()?.add_ellipse(x, y, w, h, t)
}

/// Add a translucent filled highlighter rectangle from time `t`.
#[tauri::command]
pub fn add_highlighter(
    engine: tauri::State<'_, Engine>,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    t: f64,
) -> Result<u32, String> {
    engine.session()?.add_highlighter(x, y, w, h, t)
}

/// Add an opaque redaction mask (near-black block; content under it never shows).
#[tauri::command]
pub fn add_mask(
    engine: tauri::State<'_, Engine>,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    t: f64,
) -> Result<u32, String> {
    engine.session()?.add_mask(x, y, w, h, t)
}

/// Set (or clear) the normalized output crop. `None` fields clear the crop. Off the UI thread:
/// it works out the camera's path through the whole clip again.
#[tauri::command]
pub async fn set_crop(
    app: AppHandle,
    x: Option<f64>,
    y: Option<f64>,
    w: Option<f64>,
    h: Option<f64>,
) -> Result<ClipState, String> {
    let crop = match (x, y, w, h) {
        (None, None, None, None) => None,
        (Some(x), Some(y), Some(w), Some(h)) => Some(CropRect { x, y, w, h }),
        _ => return Err("set_crop: provide all of x, y, w, h, or none to reset".into()),
    };
    run_blocking(app, "crop", move |s| {
        s.set_crop(crop)?;
        s.clip_state()
    })
    .await
}

/// Re-run the automatic zoom planner over the recorded click log at the given strength,
/// replacing the manual zoom list (undoable).
#[tauri::command]
pub async fn plan_zoom_auto(app: AppHandle, amount: f64) -> Result<Vec<ZoomKeyframe>, String> {
    run_blocking(app, "plan zoom", move |s| s.plan_zoom_auto(amount)).await
}

/// Every active display, for the record-flow source picker.
#[tauri::command]
pub fn list_displays() -> Vec<DisplayInfo> {
    crate::displays::enumerate()
}

/// Enumerable top-level windows (visible, non-tool, non-cloaked), for window capture.
#[tauri::command]
pub async fn list_windows() -> Vec<crate::windows_list::WindowInfo> {
    tauri::async_runtime::spawn_blocking(crate::windows_list::enumerate)
        .await
        .unwrap_or_default()
}

/// Snapshot every annotation (for the editor overlay).
#[tauri::command]
pub fn list_annotations(engine: tauri::State<'_, Engine>) -> Result<AnnotationSet, String> {
    engine.session()?.annotations()
}

/// Snapshot everything the editor timeline binds to (duration, trim, speed, zooms).
#[tauri::command]
pub fn clip_state(engine: tauri::State<'_, Engine>) -> Result<ClipState, String> {
    engine.session()?.clip_state()
}

/// Set how the next take starts out: click ripples, keystrokes, frame, noise removal.
#[tauri::command]
pub fn set_take_defaults(
    engine: tauri::State<'_, Engine>,
    defaults: crate::session::TakeDefaults,
) -> Result<(), String> {
    engine.session()?.set_take_defaults(defaults)
}

/// Toggle motion blur on zooms and pans.
#[tauri::command]
pub fn set_motion_blur(engine: tauri::State<'_, Engine>, on: bool) -> Result<(), String> {
    engine.session()?.set_motion_blur(on)
}

/// Toggle click ripples, expanding rings at every recorded mouse click.
#[tauri::command]
pub fn set_show_clicks(engine: tauri::State<'_, Engine>, on: bool) -> Result<(), String> {
    engine.session()?.set_show_clicks(on)
}

/// Toggle the keystroke overlay, shortcut chips (Ctrl+C…) at the bottom of the frame.
#[tauri::command]
pub fn set_show_keys(engine: tauri::State<'_, Engine>, on: bool) -> Result<(), String> {
    engine.session()?.set_show_keys(on)
}

/// Apply a framing preset ("none" | "subtle" | "studio") to preview and export.
#[tauri::command]
pub fn set_frame_preset(engine: tauri::State<'_, Engine>, preset: String) -> Result<(), String> {
    engine.session()?.set_frame_preset(&preset)
}

/// Set the backdrop behind a framed recording to a named preset (gradient or solid), the
/// compositor renders it into both the preview and the export.
#[tauri::command]
pub fn set_background_preset(engine: tauri::State<'_, Engine>, name: String) -> Result<(), String> {
    engine.session()?.set_background_preset(&name)
}

/// Set padding / corner radius / shadow strength of the frame directly.
#[tauri::command]
pub fn set_frame_style(
    engine: tauri::State<'_, Engine>,
    padding: f64,
    corner_radius: f64,
    shadow: f64,
) -> Result<(), String> {
    engine
        .session()?
        .set_frame_style(padding, corner_radius, shadow)
}

/// Use a picture file as the backdrop.
#[tauri::command]
pub async fn set_background_image(app: AppHandle, path: String) -> Result<(), String> {
    run_blocking(app, "background image", move |s| {
        s.set_background_image(&path)
    })
    .await
}

/// Set a custom solid (no `to`) or gradient backdrop.
#[tauri::command]
pub fn set_background_custom(
    engine: tauri::State<'_, Engine>,
    from: [f32; 3],
    to: Option<[f32; 3]>,
    angle: f64,
) -> Result<(), String> {
    engine.session()?.set_background_custom(from, to, angle)
}

// `tag` on the edits below: everything one gesture changes shares it and is undone in one step.

/// Move/edit a text label (omit a field to leave it unchanged).
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub fn update_text(
    engine: tauri::State<'_, Engine>,
    id: u32,
    x: Option<f64>,
    y: Option<f64>,
    text: Option<String>,
    font_size: Option<f32>,
    bold: Option<bool>,
    italic: Option<bool>,
    background: Option<bool>,
    font: Option<String>,
    tag: Option<String>,
) -> Result<(), String> {
    engine.session()?.update_text(
        id,
        x,
        y,
        text,
        font_size,
        bold,
        italic,
        background,
        font,
        tag.as_deref(),
    )
}

/// Replace a pen stroke's path (moving or resizing it).
#[tauri::command]
pub fn update_stroke(
    engine: tauri::State<'_, Engine>,
    id: u32,
    points: Vec<[f64; 2]>,
    tag: Option<String>,
) -> Result<(), String> {
    engine.session()?.update_stroke(id, &points, tag.as_deref())
}

/// Move an arrow's endpoints.
#[tauri::command]
pub fn update_arrow(
    engine: tauri::State<'_, Engine>,
    id: u32,
    fx: f64,
    fy: f64,
    tx: f64,
    ty: f64,
    tag: Option<String>,
) -> Result<(), String> {
    engine
        .session()?
        .update_arrow(id, fx, fy, tx, ty, tag.as_deref())
}

/// Move/resize a highlight box.
#[tauri::command]
pub fn update_box(
    engine: tauri::State<'_, Engine>,
    id: u32,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    tag: Option<String>,
) -> Result<(), String> {
    engine.session()?.update_box(id, x, y, w, h, tag.as_deref())
}

/// Tint an annotation (text, arrow, or box) by id.
#[tauri::command]
pub fn set_annotation_color(
    engine: tauri::State<'_, Engine>,
    id: u32,
    r: f64,
    g: f64,
    b: f64,
    tag: Option<String>,
) -> Result<(), String> {
    engine
        .session()?
        .set_annotation_color(id, r, g, b, tag.as_deref())
}

/// Restyle an arrow or highlight: thickness, (for highlights) filled vs outlined, and a
/// spotlight's corner radius.
#[tauri::command]
pub fn set_annotation_style(
    engine: tauri::State<'_, Engine>,
    id: u32,
    thickness: Option<f64>,
    filled: Option<bool>,
    radius: Option<f64>,
    curve: Option<f64>,
    tag: Option<String>,
) -> Result<(), String> {
    engine
        .session()?
        .set_annotation_style(id, thickness, filled, radius, curve, tag.as_deref())
}

/// Choose whether the next recording goes on the end of the loaded clip.
#[tauri::command]
pub fn set_append_take(engine: tauri::State<'_, Engine>, on: bool) -> Result<(), String> {
    engine.session()?.set_append_take(on);
    Ok(())
}

/// Load the built-in sample clip, to try the editor without recording anything.
#[tauri::command]
pub async fn load_sample(app: AppHandle) -> Result<RecordingSummary, String> {
    run_blocking(app, "load sample", |s| s.load_sample()).await
}

/// Add a numbered step marker at a normalized position; returns its id.
#[tauri::command]
pub fn add_step(engine: tauri::State<'_, Engine>, x: f64, y: f64, t: f64) -> Result<u32, String> {
    engine.session()?.add_step(x, y, t)
}

/// Choose whether a hide mask pixelates what it covers, or blacks it out.
#[tauri::command]
pub fn set_mask_pixelate(
    engine: tauri::State<'_, Engine>,
    id: u32,
    pixelate: bool,
) -> Result<(), String> {
    engine.session()?.set_mask_pixelate(id, pixelate)
}

/// Set the alpha/opacity (0..1) of an annotation's color.
#[tauri::command]
pub fn set_annotation_opacity(
    engine: tauri::State<'_, Engine>,
    id: u32,
    a: f64,
    tag: Option<String>,
) -> Result<(), String> {
    engine
        .session()?
        .set_annotation_opacity(id, a, tag.as_deref())
}

/// Switch a highlight between rectangle (`false`) and ellipse (`true`).
#[tauri::command]
pub fn set_highlight_shape(
    engine: tauri::State<'_, Engine>,
    id: u32,
    ellipse: bool,
) -> Result<(), String> {
    engine.session()?.set_highlight_shape(id, ellipse)
}

/// Set an arrow's head style: "arrow", "line", or "double".
#[tauri::command]
pub fn set_arrow_style(
    engine: tauri::State<'_, Engine>,
    id: u32,
    style: String,
) -> Result<(), String> {
    engine.session()?.set_arrow_style(id, &style)
}

/// Autosave: persist the edited project beside its frames for crash recovery.
#[tauri::command]
pub async fn persist_edits(app: AppHandle) -> Result<(), String> {
    run_blocking(app, "persist edits", |s| s.persist_edits()).await
}

/// The user leaves without saving an opened project's edits: they aren't offered again.
#[tauri::command]
pub async fn forget_edits(app: AppHandle) -> Result<(), String> {
    run_blocking(app, "forget edits", |s| {
        s.forget_edits();
        Ok(())
    })
    .await
}

/// Set an annotation's fade-in / fade-out lengths in seconds.
#[tauri::command]
pub fn set_annotation_fades(
    engine: tauri::State<'_, Engine>,
    id: u32,
    fade_in: f64,
    fade_out: f64,
) -> Result<(), String> {
    engine
        .session()?
        .set_annotation_fades(id, fade_in, fade_out)
}

/// Retime an annotation (text, arrow, or box): when it appears / disappears.
#[tauri::command]
pub fn update_annotation_range(
    engine: tauri::State<'_, Engine>,
    id: u32,
    start: f64,
    end: f64,
    tag: Option<String>,
) -> Result<(), String> {
    engine
        .session()?
        .update_annotation_range(id, start, end, tag.as_deref())
}

/// Revert the most recent edit; returns whether anything was undone.
#[tauri::command]
pub async fn undo(app: AppHandle) -> Result<bool, String> {
    run_blocking(app, "undo", |s| s.undo()).await
}

/// Re-apply the most recently undone edit; returns whether anything was redone.
#[tauri::command]
pub async fn redo(app: AppHandle) -> Result<bool, String> {
    run_blocking(app, "redo", |s| s.redo()).await
}

/// Paste copied annotation snapshots at `at`: the set is re-anchored so its earliest item
/// starts at `at` (relative offsets + per-item duration preserved, ends clamped to the clip).
/// The whole paste is one undo step. Returns the new items (kind + id) so the editor can
/// select the pastes.
#[tauri::command]
pub fn paste_annotations(
    engine: tauri::State<'_, Engine>,
    items: Vec<PasteItem>,
    at: f64,
) -> Result<Vec<PastedRef>, String> {
    engine.session()?.paste_annotations(items, at)
}

/// Reorder an annotation within its own type's stack. `dir` is one of
/// `"forward"` / `"backward"` / `"front"` / `"back"`. Stacking is per-type (highlights below
/// arrows below texts, fixed in both renderers), so this only moves the item relative to others
/// of its kind. One undo step per move; a no-op at the boundary succeeds silently.
#[tauri::command]
pub fn reorder_annotation(
    engine: tauri::State<'_, Engine>,
    id: u32,
    dir: String,
) -> Result<(), String> {
    engine.session()?.reorder_annotation(id, &dir)
}

/// Delete an annotation (text, arrow, or box) by id. `tag` coalesces undo history: a group
/// delete passes one shared non-empty tag so every removal in the run undoes as a single step;
/// a lone delete omits it (empty tag → its own discrete undo step, as before).
#[tauri::command]
pub fn delete_annotation(
    engine: tauri::State<'_, Engine>,
    id: u32,
    tag: Option<String>,
) -> Result<(), String> {
    engine
        .session()?
        .delete_annotation(id, tag.as_deref().unwrap_or(""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_resized_panel_keeps_its_corner_and_its_monitor() {
        let work = (0, 0, 1920, 1040);
        // Parked bottom right: it grows up and to the left.
        assert_eq!(
            resize_anchored((1484, 708, 420, 316), (600, 444), work),
            (1304, 580)
        );
        // Top left: it grows down and to the right.
        assert_eq!(
            resize_anchored((16, 16, 420, 316), (600, 444), work),
            (16, 16)
        );
        // Never off the work area (taskbar stays clear).
        assert_eq!(
            resize_anchored((1800, 900, 420, 316), (600, 444), work),
            (1320, 596)
        );
    }

    #[test]
    fn pick_panel_spot_avoids_region_and_respects_work_area() {
        let work = (0, 0, 1920, 1040);
        let panel = (420, 316);
        let margin = 16;

        // No avoid rect: defaults to bottom-right inside the work area.
        assert_eq!(
            pick_panel_spot(work, panel, margin, None),
            Some((1920 - 420 - 16, 1040 - 316 - 16))
        );

        // Tall portrait region in the center leaves bottom-right clear.
        assert_eq!(
            pick_panel_spot(work, panel, margin, Some((660, 0, 600, 1040))),
            Some((1920 - 420 - 16, 1040 - 316 - 16))
        );

        // Region covering bottom-right moves the panel to bottom-left.
        assert_eq!(
            pick_panel_spot(work, panel, margin, Some((1200, 500, 700, 520))),
            Some((16, 1040 - 316 - 16))
        );

        // Region covering the entire bottom half moves the panel to top-right.
        assert_eq!(
            pick_panel_spot(work, panel, margin, Some((0, 600, 1920, 440))),
            Some((1920 - 420 - 16, 16))
        );

        // Region covering the right half moves the panel to bottom-left.
        assert_eq!(
            pick_panel_spot(work, panel, margin, Some((1020, 0, 900, 1040))),
            Some((16, 1040 - 316 - 16))
        );

        // Almost full-screen region blocks every spot -> returns None.
        assert_eq!(
            pick_panel_spot(work, panel, margin, Some((100, 100, 1720, 840))),
            None
        );
    }
}
