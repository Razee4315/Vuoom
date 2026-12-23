//! Top-level window enumeration for the window-capture source picker, plus the client
//! rect / monitor resolution the session needs to wire a window target up.
//!
//! Pure Win32 (no windows-capture dependency), so the picker list and the capture
//! target always agree on HWNDs. Filters: visible, has a title, not a tool window, not
//! cloaked (UWP apps suspended on the desktop), and not the capture-ghost windows some
//! frameworks leave behind.

use serde::Serialize;
use vuoom_capture::CropRegion;
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, GetMonitorInfoW, MonitorFromWindow, HMONITOR, MONITORINFO,
    MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClientRect, GetWindowLongW, GetWindowTextLengthW, GetWindowTextW,
    IsWindowVisible, GWL_EXSTYLE, GWL_STYLE,
};

/// One selectable window capture source.
#[derive(Debug, Clone, Serialize)]
pub struct WindowInfo {
    pub hwnd: isize,
    pub title: String,
    /// The client area's top-left corner on the virtual desktop, in physical px: lets the
    /// record overlay light up the window under the pointer.
    pub x: i32,
    pub y: i32,
    /// Client size in physical px.
    pub w: u32,
    pub h: u32,
}

/// `WS_EX_TOOLWINDOW` (floating toolbars) — pointless as a recording subject.
const WS_EX_TOOLWINDOW: i32 = 0x80;
/// A window with no WS_CAPTION has no title bar; almost always chrome-less chrome.
const WS_CAPTION: i32 = 0xC0_0000;

/// Where the client area of `hwnd` sits inside the picture a window capture delivers: the
/// window as DWM draws it, title bar and borders included.
fn client_offset(hwnd: isize) -> Option<(u32, u32)> {
    let hwnd = HWND(hwnd as _);
    let mut frame = RECT::default();
    let size = u32::try_from(std::mem::size_of::<RECT>()).ok()?;
    let bounds = std::ptr::from_mut(&mut frame).cast();
    // SAFETY: `frame` is a live RECT of exactly `size` bytes for the call.
    unsafe { DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, bounds, size) }.ok()?;
    let mut client = POINT::default();
    // SAFETY: `client` is a live POINT for the call.
    unsafe { ClientToScreen(hwnd, &mut client) }.ok().ok()?;
    let dx = u32::try_from(client.x - frame.left).ok()?;
    let dy = u32::try_from(client.y - frame.top).ok()?;
    Some((dx, dy))
}

/// What to crop a window capture's frames to, to keep the client area `w`×`h` of `hwnd`, or
/// `region` (relative to the client area) inside it. The take's coordinates are all client
/// coordinates: with the title bar left in, the pointer, clicks and zooms all land a title
/// bar's height away from where they happened.
#[must_use]
pub fn client_crop(hwnd: isize, w: u32, h: u32, region: Option<CropRegion>) -> CropRegion {
    let (dx, dy) = client_offset(hwnd).unwrap_or((0, 0));
    offset_crop(region.unwrap_or(CropRegion { x: 0, y: 0, w, h }), dx, dy)
}

/// `r`, moved by (`dx`, `dy`).
fn offset_crop(r: CropRegion, dx: u32, dy: u32) -> CropRegion {
    CropRegion {
        x: r.x + dx,
        y: r.y + dy,
        ..r
    }
}

/// The window's display, resolved through the nearest-monitor rule.
#[must_use]
pub fn window_monitor(hwnd: isize) -> crate::session::MonitorInfo {
    let hwnd = HWND(hwnd as _);
    let hmon: HMONITOR = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: u32::try_from(std::mem::size_of::<MONITORINFO>()).unwrap_or(0),
        ..MONITORINFO::default()
    };
    if unsafe { GetMonitorInfoW(hmon, &mut info) }.as_bool() {
        return crate::session::MonitorInfo {
            // The device name is the capture-path key; the EXW variant would carry it,
            // but the plain MONITORINFO has none, so reuse the primary naming scheme.
            name: String::new(),
            x: info.rcMonitor.left,
            y: info.rcMonitor.top,
            w: (info.rcMonitor.right - info.rcMonitor.left).max(0) as u32,
            h: (info.rcMonitor.bottom - info.rcMonitor.top).max(0) as u32,
        };
    }
    crate::session::MonitorInfo {
        name: String::new(),
        x: 0,
        y: 0,
        w: 0,
        h: 0,
    }
}

/// The client rect in SCREEN coords (physical px): `(x, y, w, h)`.
///
/// # Errors
/// Fails when the HWND is no longer valid.
pub fn client_screen_rect(hwnd: isize) -> Result<(i32, i32, u32, u32), String> {
    let hwnd = HWND(hwnd as _);
    let mut rc = RECT::default();
    unsafe { GetClientRect(hwnd, &mut rc) }.map_err(|e| format!("GetClientRect failed: {e}"))?;
    let mut pt = windows::Win32::Foundation::POINT {
        x: rc.left,
        y: rc.top,
    };
    // windows-rs 0.62 files ClientToScreen under Graphics::Gdi (metadata quirk).
    // The BOOL (false = point outside the window) carries no action here.
    let _ = unsafe { windows::Win32::Graphics::Gdi::ClientToScreen(hwnd, &mut pt) };
    Ok((
        pt.x,
        pt.y,
        (rc.right - rc.left).max(0) as u32,
        (rc.bottom - rc.top).max(0) as u32,
    ))
}

/// Where the window's content starts now, in desktop pixels. `None` once it is gone or
/// minimized (it then reports a place far off the desktop, and no input reaches it).
#[must_use]
pub fn content_origin(hwnd: isize) -> Option<(i32, i32)> {
    let (x, y, w, h) = client_screen_rect(hwnd).ok()?;
    (w > 0 && h > 0).then_some((x, y))
}

/// Enumerate selectable windows, roughly z-order (top first).
#[must_use]
pub fn enumerate() -> Vec<WindowInfo> {
    let mut out: Vec<WindowInfo> = Vec::new();
    unsafe {
        let _ = EnumWindows(
            Some(enum_callback),
            windows::Win32::Foundation::LPARAM(&mut out as *mut Vec<WindowInfo> as isize),
        );
    }
    out
}

unsafe extern "system" fn enum_callback(
    hwnd: HWND,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::core::BOOL {
    let list = unsafe { &mut *(lparam.0 as *mut Vec<WindowInfo>) };
    if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
        return true.into();
    }
    let ex_style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) };
    if ex_style & WS_EX_TOOLWINDOW != 0 {
        return true.into();
    }
    let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) };
    if style & WS_CAPTION != WS_CAPTION {
        return true.into();
    }
    // Skip titleless windows early (cheap check before DWM).
    let title_len = unsafe { GetWindowTextLengthW(hwnd) };
    if title_len == 0 {
        return true.into();
    }
    // Skip cloaked UWP windows (suspended apps still "visible" to EnumWindows).
    let mut cloaked: u32 = 0;
    let hr = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            u32::try_from(std::mem::size_of::<u32>()).unwrap_or(0),
        )
    };
    if hr.is_ok() && cloaked != 0 {
        return true.into();
    }
    let mut buf = [0u16; 256];
    let len = usize::try_from(title_len).unwrap_or(0).min(buf.len());
    unsafe { GetWindowTextW(hwnd, &mut buf) };
    let title = String::from_utf16_lossy(&buf[..len]);
    let mut rc = RECT::default();
    if unsafe { GetClientRect(hwnd, &mut rc) }.is_err() {
        return true.into();
    }
    let w = (rc.right - rc.left).max(0) as u32;
    let h = (rc.bottom - rc.top).max(0) as u32;
    if w < 200 || h < 150 {
        // Tiny windows (launchers, tooltips) make poor demo subjects.
        return true.into();
    }
    let mut origin = windows::Win32::Foundation::POINT {
        x: rc.left,
        y: rc.top,
    };
    // See `client_screen_rect`: the BOOL carries no action here.
    let _ = unsafe { windows::Win32::Graphics::Gdi::ClientToScreen(hwnd, &mut origin) };
    list.push(WindowInfo {
        hwnd: hwnd.0 as isize,
        title,
        x: origin.x,
        y: origin.y,
        w,
        h,
    });
    true.into()
}
