//! Windows capture: Windows Graphics Capture via `windows-capture`, with DXGI Desktop
//! Duplication for displays it can record ([`crate::dxgi`]). Fills in `crate::os::run`.

use crate::capture::{
    clamp_region, Backend, CaptureError, CaptureOptions, CaptureSource, CapturedFrame, CropRegion,
    FramePacer, Output,
};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, TrySendError};
use std::sync::Arc;
use std::time::Duration;
use vuoom_input::Clock;
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::ID3D11Multithread;
use windows_capture::capture::{Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::{GraphicsCaptureApi, InternalCaptureControl};
use windows_capture::monitor::Monitor;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};
use windows_capture::window::Window;

/// The cursor setting for a capture. Where the OS can't change it (older Windows 10
/// builds), the system default applies: requesting a value there fails the session.
fn cursor_setting(show: bool) -> CursorCaptureSettings {
    if !GraphicsCaptureApi::is_cursor_settings_supported().unwrap_or(false) {
        return CursorCaptureSettings::Default;
    }
    if show {
        CursorCaptureSettings::WithCursor
    } else {
        CursorCaptureSettings::WithoutCursor
    }
}

/// The compositor-side frame throttle for a `max_fps` target (`0` = no cap).
///
/// Left at its default, WGC delivers a frame on every DWM composition: 144 or 240 per second
/// on a high-refresh display, each one a full GPU→CPU copy we then throw away downstream.
/// `MinUpdateInterval` makes the compositor itself coalesce updates, and it always hands us
/// the *latest* content once the interval passes, so nothing visible is ever lost. Measured
/// throttling undershoots (a 1/60 s interval yields ~45 fps, see windows-capture#190), so the
/// interval is set 1.5× tighter than the target to land at or just above it. Windows 10
/// lacks the API; there the setting is skipped and capture runs uncapped as before.
fn update_interval(max_fps: u32) -> MinimumUpdateIntervalSettings {
    let supported = GraphicsCaptureApi::is_minimum_update_interval_supported().unwrap_or(false);
    if max_fps == 0 || !supported {
        return MinimumUpdateIntervalSettings::Default;
    }
    let interval = 1.0 / (f64::from(max_fps) * 1.5);
    MinimumUpdateIntervalSettings::Custom(Duration::from_secs_f64(interval))
}

/// WGC SystemRelativeTime shares QPC's epoch but counts 100 ns ticks. Use the
/// same clock for sampling and playback, falling back to arrival time if the
/// timestamp is missing or implausible. Wide math avoids overflow on long uptimes.
fn frame_time(stamp: Option<i64>, now: i64, freq: i64) -> i64 {
    let freq = i128::from(freq);
    stamp
        .filter(|&ts| ts > 0)
        .map(|ts| i128::from(ts) * freq / 10_000_000)
        .filter(|&t| (t - i128::from(now)).abs() < freq)
        .and_then(|t| i64::try_from(t).ok())
        .unwrap_or(now)
}

/// Put a picture of size `from` at the top left of a black one of size `to`, cutting off what
/// doesn't fit.
fn place(src: &[u8], from: (u32, u32), out: &mut Vec<u8>, to: (u32, u32)) {
    let (row, out_row) = (from.0 as usize * 4, to.0 as usize * 4);
    out.clear();
    out.resize(out_row * to.1 as usize, 0);
    for px in out.as_chunks_mut::<4>().0 {
        px[3] = 255;
    }
    let shared = row.min(out_row);
    for y in 0..from.1.min(to.1) as usize {
        let (a, b) = (y * out_row, y * row);
        out[a..a + shared].copy_from_slice(&src[b..b + shared]);
    }
}

/// What a capture hands its [`Handler`].
struct Flags {
    tx: SyncSender<CapturedFrame>,
    stop: Arc<AtomicBool>,
    crop: Option<CropRegion>,
    dropped: Arc<AtomicU64>,
    max_fps: u32,
    recycle: Receiver<Vec<u8>>,
    waiting: Arc<AtomicBool>,
    /// For a window: set when it changes its size, which the frames then don't follow.
    resized: Option<Arc<AtomicBool>>,
}

struct Handler {
    tx: SyncSender<CapturedFrame>,
    clock: Clock,
    stop: Arc<AtomicBool>,
    crop: Option<CropRegion>,
    /// Frames dropped because the bounded channel was full (drain couldn't keep up). Shared
    /// with the owning [`CaptureHandle`] so the caller can surface the count to the user.
    dropped: Arc<AtomicU64>,
    /// When the picture in `staging` appeared, while it hasn't been sent: it came before the
    /// next frame was due, or the consumer had no room. Windows only sends a frame when
    /// something changes, so if nothing does after it, this is how the screen stays.
    held: Option<i64>,
    /// Whether `held` holds something, for [`supervise`] to see without the lock.
    waiting: Arc<AtomicBool>,
    /// See [`Flags::resized`].
    resized: Option<Arc<AtomicBool>>,
    /// The size of the whole window and of the frames out, as they were first.
    first_size: Option<((u32, u32), (u32, u32))>,
    /// Holds a frame of another size while it is fitted into one of the first size.
    scratch: Vec<u8>,
    /// Holds the take to its frame rate. The compositor's own throttle (see
    /// [`update_interval`]) only exists on Windows 11 and lands a little above the target;
    /// on Windows 10 every screen refresh arrives here.
    pacer: FramePacer,
    /// Frame buffers the consumer is done with (see [`CaptureHandle::recycle`]).
    recycle: Receiver<Vec<u8>>,
    staging: Option<crate::dxgi::Readback>,
    spare: Vec<u8>,
}

impl GraphicsCaptureApiHandler for Handler {
    type Flags = Flags;
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        let flags = ctx.flags;
        let clock = Clock::new();
        // A picture that was held back is read by the supervising thread (see `catch_up`),
        // while Windows may be using the same device for the next frame.
        let shared = ctx.device_context.cast::<ID3D11Multithread>()?;
        // SAFETY: a plain setting of a live device.
        unsafe {
            let _ = shared.SetMultithreadProtected(true);
        }
        Ok(Self {
            tx: flags.tx,
            clock,
            stop: flags.stop,
            crop: flags.crop,
            dropped: flags.dropped,
            held: None,
            waiting: flags.waiting,
            resized: flags.resized,
            first_size: None,
            scratch: Vec::new(),
            pacer: FramePacer::new(flags.max_fps, clock.freq()),
            recycle: flags.recycle,
            staging: None,
            spare: Vec::new(),
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        if self.stop.load(Ordering::Relaxed) {
            control.stop();
            return Ok(());
        }
        let width = frame.width();
        let height = frame.height();
        // Pace before GPU readback. A late callback can arrive right beside the next
        // one even when the compositor captured both frames a full interval apart.
        let now = self.clock.now();
        let stamp = frame.timestamp().ok().map(|ts| ts.Duration);
        let qpc = frame_time(stamp, now, self.clock.freq());
        let due = self.pacer.admit(qpc);
        let (x, y, w, h) = self
            .crop
            .map_or((0, 0, width, height), |r| clamp_region(r, width, height));
        if !self
            .staging
            .as_ref()
            .is_some_and(|s| s.fits(frame.device(), w, h))
        {
            self.staging = Some(crate::dxgi::Readback::new(
                frame.device(),
                frame.device_context(),
                frame.desc(),
                w,
                h,
            )?);
        }
        if let Some(resized) = &self.resized {
            let (whole, _) = *self.first_size.get_or_insert(((width, height), (w, h)));
            if whole != (width, height) {
                resized.store(true, Ordering::Relaxed);
            }
        }
        // On the GPU, so a frame that is too early costs next to nothing.
        let staging = self.staging.as_ref().unwrap();
        staging.copy(frame.as_raw_texture(), x, y, (0, h));
        self.held = Some(qpc);
        self.waiting.store(true, Ordering::Relaxed);
        if due && !self.deliver(true)? {
            control.stop();
        }
        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

impl Handler {
    /// Read the picture held in the staging texture and send it. `false` once nobody takes
    /// frames any more. `fresh` is a frame that just arrived, and not one tried before.
    ///
    /// Bounded, drop-newest: never block the WGC callback thread and never let full BGRA
    /// frames pile up in RAM. If the drain lags, the frame stays held until there is room or
    /// a newer one replaces it; if the drain has died (e.g. a disk write failed) the channel
    /// disconnects, so stop capturing rather than spin producing frames nothing consumes.
    fn deliver(&mut self, fresh: bool) -> Result<bool, String> {
        let (Some(qpc), Some(staging)) = (self.held, self.staging.as_ref()) else {
            return Ok(true);
        };
        let size = staging.size();
        // A window's frames keep the size it had first: the rest of the take is laid out in
        // it, and one of another size would be stretched to fit.
        let out = self.first_size.map_or(size, |(_, first)| first);
        let mut bgra = if self.spare.is_empty() {
            self.recycle.try_recv().unwrap_or_default()
        } else {
            std::mem::take(&mut self.spare)
        };
        let bytes = |(w, h): (u32, u32)| w as usize * h as usize * 4;
        if size == out {
            bgra.resize(bytes(size), 0);
            staging.read((0, size.1), &mut bgra)?;
        } else {
            self.scratch.resize(bytes(size), 0);
            staging.read((0, size.1), &mut self.scratch)?;
            place(&self.scratch, size, &mut bgra, out);
        }
        let captured = CapturedFrame {
            width: out.0,
            height: out.1,
            bgra,
            qpc,
            // Graphics Capture doesn't say what changed.
            dirty: None,
        };
        match self.tx.try_send(captured) {
            Err(TrySendError::Full(frame)) => {
                self.spare = frame.bgra;
                if fresh {
                    let n = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
                    if n == 1 || n.is_multiple_of(60) {
                        tracing::warn!("frame drain can't keep up, dropped {n} frame(s) so far");
                    }
                }
                Ok(true)
            }
            sent => {
                self.held = None;
                self.waiting.store(false, Ordering::Relaxed);
                Ok(sent.is_ok())
            }
        }
    }

    /// Send the picture that was held back once its time has come, or at once when it is the
    /// `last` chance to.
    fn catch_up(&mut self, last: bool) {
        if self.held.is_some() && (last || self.pacer.admit(self.clock.now())) {
            if let Err(e) = self.deliver(false) {
                tracing::warn!("a held back frame couldn't be read: {e}");
            }
        }
    }
}

fn supervise(
    control: windows_capture::capture::CaptureControl<
        Handler,
        <Handler as GraphicsCaptureApiHandler>::Error,
    >,
    stop: &AtomicBool,
    ready: &Sender<Backend>,
    waiting: &AtomicBool,
    max_fps: u32,
) -> Result<(), CaptureError> {
    let _ = ready.send(Backend::GraphicsCapture);
    // Often enough to send a frame that was held back when the next one is due.
    let tick = Duration::from_secs_f64(1.0 / f64::from(max_fps.clamp(5, 120)));
    let handler = control.callback();
    while !stop.load(Ordering::Relaxed) && !control.is_finished() {
        std::thread::park_timeout(tick);
        if waiting.load(Ordering::Relaxed) {
            handler.lock().catch_up(false);
        }
    }
    handler.lock().catch_up(true);
    drop(handler);
    let result = if control.is_finished() {
        control.wait()
    } else {
        control.stop()
    };
    result.map_err(|e| CaptureError::Start(e.to_string()))?;
    if !stop.load(Ordering::Relaxed) {
        return Err(CaptureError::Start("graphics capture closed".into()));
    }
    Ok(())
}

/// Whether the system lets this app record without its yellow border.
static BORDERLESS: AtomicBool = AtomicBool::new(true);

/// Ask to record without the system's yellow border, which an app from the Store may only do
/// after asking. Windows can show the question, so call it off the UI thread and before the
/// first recording. Recordings made without the permission have the border.
pub fn ask_for_borderless() {
    use windows::Graphics::Capture::{GraphicsCaptureAccess, GraphicsCaptureAccessKind};
    use windows::Security::Authorization::AppCapabilityAccess::AppCapabilityAccessStatus;

    if !GraphicsCaptureApi::is_border_settings_supported().unwrap_or(false) {
        return;
    }
    BORDERLESS.store(false, Ordering::Relaxed);
    let answer = GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless)
        .and_then(|asked| asked.join());
    match answer {
        Ok(status) => {
            tracing::info!("recording without a border: {status:?}");
            BORDERLESS.store(
                status == AppCapabilityAccessStatus::Allowed,
                Ordering::Relaxed,
            );
        }
        Err(e) => tracing::warn!("asking to record without a border failed: {e}"),
    }
}

/// Capture without the OS "being captured" highlight where the platform allows it (Windows
/// 11+, via the `IsBorderRequired` API). On Windows 10 that API is absent and the border can't
/// be removed: requesting a specific value there makes the capture session fail to start.
fn border_setting() -> DrawBorderSettings {
    let removable = GraphicsCaptureApi::is_border_settings_supported().unwrap_or(false);
    if removable && BORDERLESS.load(Ordering::Relaxed) {
        DrawBorderSettings::WithoutBorder
    } else {
        DrawBorderSettings::Default
    }
}

/// Resolve a window by HWND among the enumerable top-level windows.
fn pick_window(hwnd: isize) -> Result<Window, CaptureError> {
    let windows = Window::enumerate().map_err(|e| CaptureError::Start(e.to_string()))?;
    windows
        .into_iter()
        .find(|w| w.as_raw_hwnd() as isize == hwnd)
        .ok_or_else(|| CaptureError::Start(format!("capture window {hwnd} not found")))
}

/// Capture a top-level window's client area, **blocking** until stopped; BGRA frames go
/// to `tx`. Window frames arrive client-sized, so `crop` (when set) is client-relative.
///
/// # Errors
/// Returns [`CaptureError`] if the window or capture session cannot be started.
pub(crate) fn run_window(
    out: impl FnOnce(u32, u32) -> Output,
    stop: Arc<AtomicBool>,
    crop: Option<CropRegion>,
    hwnd: isize,
    opts: CaptureOptions,
    ready: &Sender<Backend>,
) -> Result<(), CaptureError> {
    let window = pick_window(hwnd)?;
    let (w, h) = window.rect().map_or((3840, 2160), |r| {
        (r.right.abs_diff(r.left), r.bottom.abs_diff(r.top))
    });
    let out = out(w, h);
    let waiting = Arc::new(AtomicBool::new(false));
    let settings = Settings::new(
        window,
        cursor_setting(opts.cursor),
        border_setting(),
        SecondaryWindowSettings::Default,
        update_interval(opts.max_fps),
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        Flags {
            tx: out.tx,
            stop: stop.clone(),
            crop,
            dropped: out.dropped,
            max_fps: opts.max_fps,
            recycle: out.recycle,
            waiting: Arc::clone(&waiting),
            resized: Some(out.resized),
        },
    );
    let control =
        Handler::start_free_threaded(settings).map_err(|e| CaptureError::Start(e.to_string()))?;
    supervise(control, &stop, ready, &waiting, opts.max_fps)
}

fn pick_monitor(name: Option<&str>) -> Result<Monitor, CaptureError> {
    if let Some(name) = name {
        if let Ok(monitors) = Monitor::enumerate() {
            for m in monitors {
                if m.device_name().is_ok_and(|n| n == name) {
                    return Ok(m);
                }
            }
        }
        return Err(CaptureError::Start(format!(
            "selected display '{name}' is no longer available"
        )));
    }
    Monitor::primary().map_err(|e| CaptureError::Start(e.to_string()))
}

/// Capture one display (by device name; primary if `None`), **blocking** until stopped;
/// BGRA frames go to `tx`.
///
/// # Errors
/// Returns [`CaptureError`] if the monitor or capture session cannot be started.
pub(crate) fn run_display(
    out: Output,
    stop: Arc<AtomicBool>,
    crop: Option<CropRegion>,
    monitor: Option<&str>,
    opts: CaptureOptions,
    ready: &Sender<Backend>,
) -> Result<(), CaptureError> {
    let monitor = pick_monitor(monitor)?;
    let waiting = Arc::new(AtomicBool::new(false));
    let settings = Settings::new(
        monitor,
        cursor_setting(opts.cursor),
        border_setting(),
        SecondaryWindowSettings::Default,
        update_interval(opts.max_fps),
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        Flags {
            tx: out.tx,
            stop: stop.clone(),
            crop,
            dropped: out.dropped,
            max_fps: opts.max_fps,
            recycle: out.recycle,
            waiting: Arc::clone(&waiting),
            resized: None,
        },
    );
    let control =
        Handler::start_free_threaded(settings).map_err(|e| CaptureError::Start(e.to_string()))?;
    supervise(control, &stop, ready, &waiting, opts.max_fps)
}

/// Whether a recording of this display (by device name; primary if `None`) would use
/// Desktop Duplication, and so keep Vuoom's capture-excluded windows out of it wherever they
/// sit. Opens a duplication to find out, and releases it.
#[must_use]
pub fn duplication_available(monitor: Option<&str>) -> bool {
    pick_monitor(monitor).is_ok_and(crate::dxgi::available)
}

/// Capture a display, **blocking** until stopped: with Desktop Duplication when it can record
/// this display, else with WGC. `ready` hears which one runs before the first frame.
fn run_monitor(
    out: impl FnOnce(u32, u32) -> Output,
    stop: Arc<AtomicBool>,
    crop: Option<CropRegion>,
    monitor: Option<&str>,
    opts: CaptureOptions,
    ready: &Sender<Backend>,
) -> Result<(), CaptureError> {
    let picked = pick_monitor(monitor)?;
    let out = out(
        picked.width().unwrap_or(3840),
        picked.height().unwrap_or(2160),
    );
    let mut active = false;
    let started = || {
        active = true;
        let _ = ready.send(Backend::DesktopDuplication);
    };
    match crate::dxgi::run(picked, &out, &stop, crop, opts, started) {
        Ok(()) => Ok(()),
        Err(e) if active => Err(CaptureError::Start(e)),
        Err(e) => {
            tracing::info!("desktop duplication unavailable ({e}), using graphics capture");
            run_display(out, stop, crop, monitor, opts, ready)
        }
    }
}

/// Run a capture of `source`, **blocking** until stopped; `ready` hears which API runs.
pub(crate) fn run(
    source: &CaptureSource,
    out: impl FnOnce(u32, u32) -> Output,
    stop: Arc<AtomicBool>,
    crop: Option<CropRegion>,
    opts: CaptureOptions,
    ready: &Sender<Backend>,
) -> Result<(), CaptureError> {
    match source {
        CaptureSource::Monitor { name } => {
            run_monitor(out, stop, crop, name.as_deref(), opts, ready)
        }
        CaptureSource::Window { hwnd } => run_window(out, stop, crop, *hwnd, opts, ready),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delayed_callbacks_keep_evenly_spaced_frames_and_skip_early_refreshes() {
        let mut pacer = FramePacer::new(60, 60_000);
        let mut frame = |stamp, now| {
            let qpc = frame_time(Some(stamp), now, 60_000);
            pacer.admit(qpc).then_some(qpc)
        };
        assert_eq!(frame(10_000_000, 60_920), Some(60_000));
        assert_eq!(frame(10_166_667, 61_010), Some(61_000));
        assert_eq!(frame(10_250_000, 61_990), None);
        assert_eq!(frame(10_333_334, 62_020), Some(62_000));
    }

    #[test]
    fn unusable_timestamps_fall_back_to_arrival_time() {
        assert_eq!(frame_time(None, 1000, 60_000), 1000);
        assert_eq!(frame_time(Some(0), 3000, 60_000), 3000);
        assert_eq!(frame_time(Some(i64::MAX), 5000, 60_000), 5000);
    }

    #[test]
    fn a_resized_window_is_neither_stretched_nor_misread() {
        // 2x2, each pixel its own shade, into a wider and lower picture and a smaller one.
        let px = |v: u8| [v, v, v, 255];
        let src: Vec<u8> = [1, 2, 3, 4].into_iter().flat_map(px).collect();
        let mut out = vec![9; 5]; // what a reused buffer still holds doesn't matter
        place(&src, (2, 2), &mut out, (3, 1));
        assert_eq!(out, [px(1), px(2), px(0)].concat());
        place(&src, (2, 2), &mut out, (1, 3));
        assert_eq!(out, [px(1), px(3), px(0)].concat());
    }
}
