//! Top-level window enumeration for the window-capture picker (macOS).
//!
//! ScreenCaptureKit lists the windows (the same source the capture itself resolves ids
//! against, so the two always agree). A window's id is its `CGWindowID`, carried in the
//! `hwnd` field the Windows build uses for HWNDs. Geometry is in the pixel space input
//! events use (`vuoom_input::mac`).

use crate::session::MonitorInfo;
use serde::Serialize;
use vuoom_capture::{CropRegion, ShareableWindow};
use vuoom_input::mac::Display;

thread_local! {
    // enter_overlay asks for the rect and then the monitor on the same thread.
    static RESOLVED: std::cell::RefCell<Option<(isize, MonitorInfo)>> = const { std::cell::RefCell::new(None) };
}

/// One selectable window capture source.
#[derive(Debug, Clone, Serialize)]
pub struct WindowInfo {
    /// The `CGWindowID`.
    pub hwnd: isize,
    pub title: String,
    /// The window's top-left corner in pixels (see the module docs).
    pub x: i32,
    pub y: i32,
    /// Size in pixels.
    pub w: u32,
    pub h: u32,
}

fn to_info(w: &ShareableWindow, displays: &[Display]) -> WindowInfo {
    let (x, y, pw, ph) = pixel_rect(w, display_for(w, displays));
    let title = if w.title.contains(&w.app) {
        w.title.clone()
    } else {
        format!("{}: {}", w.app, w.title)
    };
    WindowInfo {
        hwnd: w.id as isize,
        title,
        x,
        y,
        w: pw,
        h: ph,
    }
}

fn display_for<'a>(w: &ShareableWindow, list: &'a [Display]) -> Option<&'a Display> {
    let (cx, cy) = (w.x + w.w / 2.0, w.y + w.h / 2.0);
    list.iter()
        .find(|d| cx >= d.x && cx < d.x + d.w && cy >= d.y && cy < d.y + d.h)
        .or_else(|| list.iter().find(|d| d.primary))
}

/// Use the center display for the whole rect, as ScreenCaptureKit does.
fn pixel_rect(w: &ShareableWindow, display: Option<&Display>) -> (i32, i32, u32, u32) {
    let scale = display.map_or(1.0, |d| d.scale);
    (
        (w.x * scale).round() as i32,
        (w.y * scale).round() as i32,
        (w.w * scale).round() as u32,
        (w.h * scale).round() as u32,
    )
}

fn find(id: isize) -> Option<vuoom_capture::ShareableWindow> {
    vuoom_capture::shareable_windows()
        .ok()?
        .into_iter()
        .find(|w| w.id as isize == id)
}

/// What to crop a window capture's frames to. macOS window frames are the window itself
/// (no separate client area), so it is `region` or the whole window.
#[must_use]
pub fn client_crop(_hwnd: isize, w: u32, h: u32, region: Option<CropRegion>) -> CropRegion {
    region.unwrap_or(CropRegion { x: 0, y: 0, w, h })
}

/// The display the window is mostly on.
#[must_use]
pub fn window_monitor(hwnd: isize) -> crate::session::MonitorInfo {
    if let Some((_, mon)) = RESOLVED
        .with(|slot| slot.take())
        .filter(|(id, _)| *id == hwnd)
    {
        return mon;
    }
    let list = vuoom_input::mac::displays();
    let window = find(hwnd);
    monitor_info(
        window
            .as_ref()
            .and_then(|w| display_for(w, &list))
            .or_else(|| list.iter().find(|d| d.primary)),
    )
}

fn monitor_info(d: Option<&Display>) -> MonitorInfo {
    match d {
        Some(d) => {
            let (x, y) = d.pixel_origin();
            crate::session::MonitorInfo {
                name: d.id.to_string(),
                x,
                y,
                w: d.px_w,
                h: d.px_h,
            }
        }
        None => crate::session::MonitorInfo {
            name: String::new(),
            x: 0,
            y: 0,
            w: 0,
            h: 0,
        },
    }
}

/// The window's rect in pixels: `(x, y, w, h)`.
///
/// # Errors
/// When the window is gone.
pub fn client_screen_rect(hwnd: isize) -> Result<(i32, i32, u32, u32), String> {
    let w = find(hwnd).ok_or_else(|| "the window is no longer on screen".to_string())?;
    Ok(resolve(&w, &vuoom_input::mac::displays()))
}

/// Where the window starts now, in the pixel space the input events of a recording use (see
/// `vuoom_input::mac::record_scale_of`). `None` once it is gone.
#[must_use]
pub fn content_origin(hwnd: isize) -> Option<(i32, i32)> {
    let (x, y) = vuoom_capture::window_position(u32::try_from(hwnd).ok()?)?;
    Some(vuoom_input::mac::to_pixels(x, y))
}

fn resolve(w: &ShareableWindow, list: &[Display]) -> (i32, i32, u32, u32) {
    let d = display_for(w, list);
    RESOLVED.with(|slot| *slot.borrow_mut() = Some((w.id as isize, monitor_info(d))));
    pixel_rect(w, d)
}

/// Enumerate selectable windows, front to back.
#[must_use]
pub fn enumerate() -> Vec<WindowInfo> {
    match vuoom_capture::shareable_windows() {
        Ok(list) => {
            let displays = vuoom_input::mac::displays();
            list.iter().map(|w| to_info(w, &displays)).collect()
        }
        Err(e) => {
            tracing::warn!("could not list windows: {e}");
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn straddling_window_uses_one_snapshot_and_one_scale() {
        let list = [Display {
            id: 2,
            x: 1440.0,
            y: 0.0,
            w: 1024.0,
            h: 768.0,
            px_w: 2048,
            px_h: 1536,
            scale: 2.0,
            primary: false,
        }];
        let w = ShareableWindow {
            id: 5,
            title: String::new(),
            app: String::new(),
            x: 1400.0,
            y: 10.0,
            w: 300.0,
            h: 200.0,
        };
        let info = to_info(&w, &list);
        assert_eq!((info.x, info.y, info.w, info.h), (2800, 20, 600, 400));
        assert_eq!(resolve(&w, &list), (2800, 20, 600, 400));
        assert_eq!(window_monitor(5).name, "2");
        assert!(RESOLVED.with(|slot| slot.borrow().is_none()));
    }
}
