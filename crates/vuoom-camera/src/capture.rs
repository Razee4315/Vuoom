//! Webcam capture through Media Foundation's source reader.
//!
//! One thread per camera. It opens the device, picks a native format ([`choose_format`]:
//! the widest at most [`MAX_WIDTH`] wide at 24 fps or better, nearest 30 fps), and asks the
//! reader for RGB32, which Media Foundation converts to from whatever the camera sends
//! (MJPG, NV12, YUY2). Every frame is scaled down if needed, encoded as a JPEG and kept as
//! the latest frame for the live preview bubble.
//!
//! Opening a camera takes a moment, so it's opened while the user frames the shot (the
//! preview needs it anyway) and [`CameraRecorder::record`] then starts writing frames to a
//! track on the spot: the recording never waits for the device.
//!
//! Times: the reader's sample timestamps are steady but count from when the camera
//! started, so [`Pin`] ties them to the recording clock by the first frame's arrival, and
//! re-ties them if they ever drift more than [`REPIN_SECS`] from arrival time.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::store::TrackWriter;

/// Widest frame stored; larger camera formats are scaled down to this.
pub const MAX_WIDTH: u32 = 960;
/// Formats slower than this are a last resort.
const MIN_FPS: f64 = 24.0;
/// The frame rate aimed for among fast enough formats.
const TARGET_FPS: f64 = 30.0;
/// Timestamp drift from arrival time beyond which the clock tie is redone.
pub const REPIN_SECS: f64 = 0.25;
/// How long starting waits for the camera to open, and stopping for the thread to end.
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);
const STOP_TIMEOUT: Duration = Duration::from_secs(3);
/// Frames between flushes of the track file (so a crash keeps nearly everything).
const FLUSH_EVERY: u64 = 30;

/// A camera, as the recording UI lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Camera {
    /// Stable device id (the symbolic link).
    pub id: String,
    pub name: String,
}

/// The recording's time origin on the performance-counter clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Clock {
    pub start_qpc: i64,
    pub freq: i64,
}

impl Clock {
    /// Seconds from the origin to the counter value `qpc`.
    #[must_use]
    pub fn seconds(&self, qpc: i64) -> f64 {
        (qpc - self.start_qpc) as f64 / self.freq.max(1) as f64
    }
}

/// A native format a camera offers.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Format {
    pub width: u32,
    pub height: u32,
    pub fps: f64,
}

/// Pick the format to record from what a camera offers: fast enough (24 fps or better)
/// first, then one that fits [`MAX_WIDTH`] (the widest such, or else the narrowest of the
/// rest), then the frame rate nearest 30. Returns an index into `formats`.
#[must_use]
pub fn choose_format(formats: &[Format]) -> Option<usize> {
    let key = |f: &Format| {
        let fast = f.fps + 0.5 >= MIN_FPS;
        let fits = f.width <= MAX_WIDTH;
        let width = i64::from(f.width);
        let size = if fits { width } else { -width };
        let rate = -((f.fps - TARGET_FPS).abs() * 1000.0) as i64;
        (fast, fits, size, rate)
    };
    formats
        .iter()
        .enumerate()
        .max_by_key(|&(_, f)| key(f))
        .map(|(i, _)| i)
}

/// The stored size for frames of `w`×`h`: at most [`MAX_WIDTH`] wide with the aspect kept
/// and even dimensions.
#[must_use]
pub fn fit(w: u32, h: u32) -> (u32, u32) {
    if w <= MAX_WIDTH {
        return (w, h);
    }
    let th = u64::from(h) * u64::from(MAX_WIDTH) / u64::from(w);
    (MAX_WIDTH, ((th as u32) & !1).max(2))
}

/// Reusable intermediate buffers for [`downscale_into`], eliminating per-frame heap
/// allocations on the capture thread.
#[derive(Default)]
pub(crate) struct DownscaleScratch {
    x_spans: Vec<(usize, usize, f32, f32, f32)>,
    horiz: Vec<[f32; 4]>,
    row_acc: Vec<[f32; 4]>,
}

/// Separable fractional area-filter downscale of a BGRA image from `w`×`h` to `tw`×`th`,
/// writing tightly packed BGRA bytes into `out` while reusing `scratch`.
pub(crate) fn downscale_into(
    src: &[u8],
    w: u32,
    h: u32,
    tw: u32,
    th: u32,
    scratch: &mut DownscaleScratch,
    out: &mut Vec<u8>,
) {
    let (w, h, tw, th) = (w as usize, h as usize, tw as usize, th as usize);
    out.clear();
    if w == 0 || h == 0 || tw == 0 || th == 0 || src.len() < w * h * 4 {
        return;
    }
    if w == tw && h == th {
        out.extend_from_slice(&src[..w * h * 4]);
        return;
    }

    // Pass 1: horizontal fractional box-area filter (`w × h` u8 BGRA -> `tw × h` f32 BGRA).
    let scale_x = w as f32 / tw as f32;
    let wf = w as f32;
    scratch.x_spans.clear();
    scratch.x_spans.reserve(tw);
    for tx in 0..tw {
        let fx0 = (tx as f32 * scale_x).min(wf);
        let fx1 = ((tx + 1) as f32 * scale_x).min(wf);
        let ix0 = (fx0.floor() as usize).min(w - 1);
        let ix1 = ((fx1.ceil() as usize).max(ix0 + 1)).min(w);
        let first_w = ((ix0 + 1) as f32).min(fx1) - (ix0 as f32).max(fx0);
        let last_w = if ix1 > ix0 + 1 {
            ((ix1 as f32).min(fx1) - ((ix1 - 1) as f32).max(fx0)).max(0.0)
        } else {
            0.0
        };
        let inv_span = 1.0 / (fx1 - fx0).max(1e-6);
        scratch.x_spans.push((ix0, ix1, first_w, last_w, inv_span));
    }

    scratch.horiz.clear();
    scratch.horiz.reserve(tw * h);
    for y in 0..h {
        let row_base = y * w * 4;
        for &(ix0, ix1, first_w, last_w, inv_span) in &scratch.x_spans {
            let p0 = row_base + ix0 * 4;
            let mut acc = [
                f32::from(src[p0]) * first_w,
                f32::from(src[p0 + 1]) * first_w,
                f32::from(src[p0 + 2]) * first_w,
                f32::from(src[p0 + 3]) * first_w,
            ];
            if ix1 > ix0 + 1 {
                for x in (ix0 + 1)..(ix1 - 1) {
                    let p = row_base + x * 4;
                    acc[0] += f32::from(src[p]);
                    acc[1] += f32::from(src[p + 1]);
                    acc[2] += f32::from(src[p + 2]);
                    acc[3] += f32::from(src[p + 3]);
                }
                if last_w > 0.0 {
                    let pl = row_base + (ix1 - 1) * 4;
                    acc[0] += f32::from(src[pl]) * last_w;
                    acc[1] += f32::from(src[pl + 1]) * last_w;
                    acc[2] += f32::from(src[pl + 2]) * last_w;
                    acc[3] += f32::from(src[pl + 3]) * last_w;
                }
            }
            scratch.horiz.push([
                acc[0] * inv_span,
                acc[1] * inv_span,
                acc[2] * inv_span,
                acc[3] * inv_span,
            ]);
        }
    }

    // Pass 2: vertical fractional box-area filter (`tw × h` f32 BGRA -> `tw × th` u8 BGRA).
    let scale_y = h as f32 / th as f32;
    let hf = h as f32;
    out.reserve(tw * th * 4);
    scratch.row_acc.resize(tw, [0.0; 4]);
    for ty in 0..th {
        let fy0 = (ty as f32 * scale_y).min(hf);
        let fy1 = ((ty + 1) as f32 * scale_y).min(hf);
        let iy0 = (fy0.floor() as usize).min(h - 1);
        let iy1 = ((fy1.ceil() as usize).max(iy0 + 1)).min(h);
        let inv_span = 1.0 / (fy1 - fy0).max(1e-6);

        scratch.row_acc.fill([0.0; 4]);
        for y in iy0..iy1 {
            let wy = ((y + 1) as f32).min(fy1) - (y as f32).max(fy0);
            if wy <= 0.0 {
                continue;
            }
            let hrow = &scratch.horiz[y * tw..(y + 1) * tw];
            for (dst, src_px) in scratch.row_acc.iter_mut().zip(hrow) {
                dst[0] += src_px[0] * wy;
                dst[1] += src_px[1] * wy;
                dst[2] += src_px[2] * wy;
                dst[3] += src_px[3] * wy;
            }
        }
        for acc in &scratch.row_acc {
            out.extend_from_slice(&[
                (acc[0] * inv_span + 0.5).clamp(0.0, 255.0) as u8,
                (acc[1] * inv_span + 0.5).clamp(0.0, 255.0) as u8,
                (acc[2] * inv_span + 0.5).clamp(0.0, 255.0) as u8,
                (acc[3] * inv_span + 0.5).clamp(0.0, 255.0) as u8,
            ]);
        }
    }
}

/// Area-average a BGRA image of `w`×`h` down to `tw`×`th` using separable fractional area
/// filtering (eliminates integer-stepped stair-stepping on non-integer ratios like 1280→960).
#[must_use]
pub fn downscale(src: &[u8], w: u32, h: u32, tw: u32, th: u32) -> Vec<u8> {
    let mut scratch = DownscaleScratch::default();
    let mut out = Vec::with_capacity(tw as usize * th as usize * 4);
    downscale_into(src, w, h, tw, th, &mut scratch, &mut out);
    out
}

/// Ties a camera's sample timestamps to the recording clock.
#[derive(Debug, Default, Clone, Copy)]
pub struct Pin {
    offset: Option<f64>,
}

impl Pin {
    /// Recording time of a frame stamped `stamp` (100 ns units, any origin) that arrived
    /// `arrived` seconds into the recording.
    pub fn place(&mut self, stamp: i64, arrived: f64) -> f64 {
        let t = stamp as f64 / 1e7;
        let offset = match self.offset {
            Some(o) if (t + o - arrived).abs() <= REPIN_SECS => o,
            _ => arrived - t,
        };
        self.offset = Some(offset);
        t + offset
    }
}

/// Where recorded frames go: the track, the clock that times them, and the tie from the
/// camera's timestamps to that clock.
struct Sink {
    writer: TrackWriter,
    clock: Clock,
    pin: Pin,
}

impl Sink {
    /// Append a frame stamped `stamp` that arrived at counter value `arrived_qpc`. Returns
    /// whether it was written.
    fn push(&mut self, stamp: i64, arrived_qpc: i64, jpeg: &[u8]) -> Result<bool, String> {
        let arrived = self.clock.seconds(arrived_qpc);
        let t = self.pin.place(stamp, arrived);
        self.writer.push(t, jpeg)
    }
}

/// What the capture thread shares with its owner.
struct Shared {
    stop: AtomicBool,
    /// Frames written to the current track.
    frames: AtomicU64,
    latest: Mutex<Option<Arc<Vec<u8>>>>,
    /// Set by [`CameraRecorder::record`]; frames only reach the preview until then.
    sink: Mutex<Option<Sink>>,
}

impl Shared {
    fn sink(&self) -> std::sync::MutexGuard<'_, Option<Sink>> {
        self.sink.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Record one encoded frame: into the track when recording, and as the latest preview.
    fn deliver(&self, stamp: i64, arrived_qpc: i64, jpeg: Vec<u8>) -> Result<(), String> {
        if let Some(sink) = self.sink().as_mut() {
            if sink.push(stamp, arrived_qpc, &jpeg)? {
                let n = self.frames.fetch_add(1, Ordering::Relaxed) + 1;
                if n.is_multiple_of(FLUSH_EVERY) {
                    sink.writer.flush()?;
                }
            }
        }
        let mut latest = self.latest.lock().unwrap_or_else(|e| e.into_inner());
        *latest = Some(Arc::new(jpeg));
        Ok(())
    }

    /// Close the track, if one is being written. Returns its frame count.
    fn close(&self) -> Result<u64, String> {
        self.sink().take().map_or(Ok(0), |s| s.writer.finish())
    }
}

/// A running camera. Stop it with [`CameraRecorder::finish`]; dropping it stops it too.
pub struct CameraRecorder {
    shared: Arc<Shared>,
    done: Option<Receiver<Result<(), String>>>,
    size: (u32, u32),
}

impl CameraRecorder {
    /// Open the camera `id` (`None`: the first one) and start its live preview. Blocks
    /// until the camera delivers its format (a moment, sometimes a second or two).
    ///
    /// # Errors
    /// Returns a message if the camera can't be opened.
    pub fn open(id: Option<String>) -> Result<Self, String> {
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            frames: AtomicU64::new(0),
            latest: Mutex::new(None),
            sink: Mutex::new(None),
        });
        let (ready_tx, ready_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let thread_shared = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("vuoom-camera".into())
            .spawn(move || {
                let r = imp::run(id.as_deref(), &thread_shared, &ready_tx);
                let _ = done_tx.send(r);
            })
            .map_err(|e| format!("camera thread: {e}"))?;
        match ready_rx.recv_timeout(OPEN_TIMEOUT) {
            Ok(Ok(size)) => Ok(Self {
                shared,
                done: Some(done_rx),
                size,
            }),
            Ok(Err(e)) => Err(e),
            Err(_) => {
                shared.stop.store(true, Ordering::Relaxed);
                Err("the camera did not start".into())
            }
        }
    }

    /// Start writing frames to a new track at `path`, timed by `clock`, from the next frame
    /// on. A track already being written is closed first.
    ///
    /// # Errors
    /// Returns a message if the track file can't be created.
    pub fn record(&self, path: &Path, clock: Clock) -> Result<(), String> {
        let writer = TrackWriter::create(path)?;
        let old = self.shared.sink().replace(Sink {
            writer,
            clock,
            pin: Pin::default(),
        });
        self.shared.frames.store(0, Ordering::Relaxed);
        if let Some(old) = old {
            old.writer.finish()?;
        }
        Ok(())
    }

    /// The stored frame size.
    #[must_use]
    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// The most recent frame as a JPEG, for the live preview.
    #[must_use]
    pub fn latest_jpeg(&self) -> Option<Arc<Vec<u8>>> {
        let latest = self.shared.latest.lock();
        latest.unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Stop the camera and close the track. Returns the frames recorded. A camera that
    /// hangs doesn't hold the recording up: after a few seconds the track is closed with
    /// the frames already written and the thread is left to end on its own.
    ///
    /// # Errors
    /// Returns a message if capture failed or the track couldn't be closed.
    pub fn finish(mut self) -> Result<u64, String> {
        self.shared.stop.store(true, Ordering::Relaxed);
        let captured = match self.done.take().map(|d| d.recv_timeout(STOP_TIMEOUT)) {
            Some(Ok(result)) => result,
            Some(Err(_)) => {
                tracing::warn!("the camera did not stop in time; keeping the frames written");
                Ok(())
            }
            None => Ok(()),
        };
        let frames = self.shared.close()?;
        captured.map(|()| frames)
    }
}

impl Drop for CameraRecorder {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
    }
}

/// Cameras connected now.
///
/// # Errors
/// Returns a message if the device list can't be read.
pub fn list_cameras() -> Result<Vec<Camera>, String> {
    imp::list()
}

#[cfg(windows)]
mod imp {
    use super::{choose_format, downscale_into, fit, Camera, DownscaleScratch, Format, Shared};
    use crate::jpeg;
    use std::ptr::addr_of_mut;
    use std::sync::atomic::Ordering;
    use std::sync::mpsc::Sender;
    use windows::core::{Error, Interface, GUID, PWSTR};
    use windows::Win32::Foundation::E_FAIL;
    use windows::Win32::Media::MediaFoundation::*;
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::System::Performance::QueryPerformanceCounter;

    fn err(e: Error) -> String {
        format!("camera: {e}")
    }

    fn pack(a: u32, b: u32) -> u64 {
        (u64::from(a) << 32) | u64::from(b)
    }

    fn unpack(v: u64) -> (u32, u32) {
        ((v >> 32) as u32, v as u32)
    }

    struct MediaFoundation {
        _com: Option<crate::Com>,
    }

    impl Drop for MediaFoundation {
        fn drop(&mut self) {
            // SAFETY: the reader and device objects are gone, COM is still live.
            let _ = unsafe { MFShutdown() };
        }
    }

    fn startup() -> Result<MediaFoundation, String> {
        let com = crate::com();
        // SAFETY: pair each successful startup with one shutdown on this worker.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.map_err(err)?;
        Ok(MediaFoundation { _com: com })
    }

    #[test]
    fn nested_startups_release_the_worker_apartment() {
        use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
        std::thread::spawn(|| {
            let outer = startup().unwrap();
            drop(startup().unwrap());
            drop(outer);
            // SAFETY: a fresh initialization after both guards have gone away.
            let status = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            assert_eq!(status.0, 0);
            // SAFETY: balance the probe.
            unsafe { CoUninitialize() };
        })
        .join()
        .unwrap();
    }

    /// The performance counter now.
    fn qpc_now() -> i64 {
        let mut q = 0i64;
        // SAFETY: writes the counter into a local.
        let _ = unsafe { QueryPerformanceCounter(&mut q) };
        q
    }

    /// A string attribute of a device, or "" when it has none.
    fn string(a: &IMFActivate, key: &GUID) -> String {
        let mut p = PWSTR::null();
        let mut len = 0u32;
        // SAFETY: on success Media Foundation allocates the string; it's copied, then freed.
        unsafe {
            if a.GetAllocatedString(key, &mut p, &mut len).is_err() {
                return String::new();
            }
            let s = p.to_string().unwrap_or_default();
            CoTaskMemFree(Some(p.0 as *const _));
            s
        }
    }

    /// Every video capture device, with its activation object.
    fn devices() -> Result<Vec<(IMFActivate, Camera)>, String> {
        // SAFETY: device enumeration; each element of the returned array is taken out
        // (so nothing is released twice) and the array is then freed as the API requires.
        unsafe {
            let mut attrs: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut attrs, 1).map_err(err)?;
            let attrs = attrs.ok_or("camera attributes")?;
            let kind = &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE;
            let video = &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID;
            attrs.SetGUID(kind, video).map_err(err)?;
            let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;
            let listed = MFEnumDeviceSources(&attrs, &mut list, &mut count);
            listed.map_err(err)?;
            let mut out = Vec::new();
            for i in 0..count as usize {
                if let Some(a) = (*list.add(i)).take() {
                    let id = string(&a, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK);
                    let name = string(&a, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME);
                    out.push((a, Camera { id, name }));
                }
            }
            if !list.is_null() {
                CoTaskMemFree(Some(list as *const _));
            }
            Ok(out)
        }
    }

    pub fn list() -> Result<Vec<Camera>, String> {
        let _mf = startup()?;
        Ok(devices()?.into_iter().map(|(_, c)| c).collect())
    }

    /// An open camera, delivering RGB32 frames of `width`×`height`.
    struct Opened {
        source: IMFMediaSource,
        reader: IMFSourceReader,
        width: u32,
        height: u32,
        /// Bytes from one row to the next when the buffer isn't 2D (negative: bottom-up).
        stride: i32,
    }

    impl Drop for Opened {
        fn drop(&mut self) {
            // SAFETY: shutting the device down releases it (and turns its light off).
            let _ = unsafe { self.source.Shutdown() };
        }
    }

    fn layout(reader: &IMFSourceReader, stream: u32) -> Result<(u32, u32, i32), String> {
        // SAFETY: query the complete current layout before accepting another sample.
        unsafe {
            let current = reader.GetCurrentMediaType(stream).map_err(err)?;
            let subtype = current.GetGUID(&MF_MT_SUBTYPE).map_err(err)?;
            let size = current.GetUINT64(&MF_MT_FRAME_SIZE).map_err(err)?;
            let stride = current.GetUINT32(&MF_MT_DEFAULT_STRIDE).ok();
            checked_layout(subtype, size, stride)
                .ok_or_else(|| "its video format isn't supported".into())
        }
    }

    fn checked_layout(subtype: GUID, size: u64, stride: Option<u32>) -> Option<(u32, u32, i32)> {
        let (w, h) = unpack(size);
        let row = w.checked_mul(4)?;
        let pitch = stride.unwrap_or(row) as i32;
        if subtype != MFVideoFormat_RGB32 || w == 0 || h == 0 || pitch.unsigned_abs() < row {
            return None;
        }
        row.checked_mul(h)?;
        Some((w, h, pitch))
    }

    fn open(id: Option<&str>) -> Result<Opened, String> {
        let mut all = devices()?;
        let pick = match id {
            Some(id) => all.iter().position(|(_, c)| c.id == id),
            None => (!all.is_empty()).then_some(0),
        };
        let (activate, camera) = all.swap_remove(pick.ok_or("camera unavailable")?);
        let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        // SAFETY: Media Foundation setup calls on live interfaces.
        unsafe {
            let source: IMFMediaSource = activate
                .ActivateObject()
                .map_err(|e| format!("{} is unavailable ({e})", camera.name))?;
            let mut attrs: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut attrs, 1).map_err(err)?;
            let attrs = attrs.ok_or("camera attributes")?;
            attrs
                .SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)
                .map_err(err)?;
            let made = MFCreateSourceReaderFromMediaSource(&source, &attrs);
            let reader = made.map_err(err)?;

            // What the camera can do.
            let mut formats = Vec::new();
            let mut rates = Vec::new();
            let native = |i| reader.GetNativeMediaType(stream, i).ok();
            for t in (0u32..).map_while(native) {
                let Ok(size) = t.GetUINT64(&MF_MT_FRAME_SIZE) else {
                    continue;
                };
                let rate = t.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(pack(30, 1));
                let (width, height) = unpack(size);
                let (num, den) = unpack(rate);
                let fps = f64::from(num) / f64::from(den.max(1));
                formats.push(Format { width, height, fps });
                rates.push(rate);
            }

            // Ask for RGB32 at the chosen size and rate; Media Foundation converts.
            let rgb = || -> windows::core::Result<IMFMediaType> {
                let t = MFCreateMediaType()?;
                t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
                Ok(t)
            };
            let chosen = choose_format(&formats).is_some_and(|i| {
                let f = formats[i];
                let Ok(t) = rgb() else {
                    return false;
                };
                let sized = t
                    .SetUINT64(&MF_MT_FRAME_SIZE, pack(f.width, f.height))
                    .and_then(|()| t.SetUINT64(&MF_MT_FRAME_RATE, rates[i]));
                sized.is_ok() && reader.SetCurrentMediaType(stream, None, &t).is_ok()
            });
            if !chosen {
                // Any size the reader can convert.
                let t = rgb().map_err(err)?;
                reader
                    .SetCurrentMediaType(stream, None, &t)
                    .map_err(|e| format!("{} has no usable format ({e})", camera.name))?;
            }
            let (width, height, stride) = layout(&reader, stream)?;
            Ok(Opened {
                source,
                reader,
                width,
                height,
                stride,
            })
        }
    }

    /// Copy `h` rows of `w` BGRX pixels, `pitch` bytes apart (negative: bottom-up), into
    /// `out` as top-down BGRA with opaque alpha (reusing `out`'s allocation).
    ///
    /// # Safety
    /// Every row `row0 + y * pitch` for `y < h` must be readable for `w * 4` bytes.
    unsafe fn copy_rows_into(row0: *const u8, pitch: isize, w: usize, h: usize, out: &mut Vec<u8>) {
        out.clear();
        out.reserve(w * h * 4);
        for y in 0..h {
            // SAFETY: guaranteed by the caller.
            let row = unsafe { std::slice::from_raw_parts(row0.offset(pitch * y as isize), w * 4) };
            let (pixels, _) = row.as_chunks::<4>();
            out.extend(pixels.iter().flat_map(|p| [p[0], p[1], p[2], 255]));
        }
    }

    // Both ends must fit, including the rows before scanline zero for bottom-up frames.
    fn rows_fit(offset: usize, pitch: i32, row: usize, h: usize, len: usize) -> bool {
        let step = pitch.unsigned_abs() as usize;
        let Some(span) = step.checked_mul(h.saturating_sub(1)) else {
            return false;
        };
        if step < row || h == 0 || row > len || offset > len - row {
            return false;
        }
        if pitch < 0 {
            span <= offset
        } else {
            span <= len - row - offset
        }
    }

    #[test]
    fn reject_bad_renegotiations_and_short_locks() {
        let size = pack(8, 2);
        assert!(checked_layout(MFVideoFormat_RGB32, size, None).is_some());
        assert!(checked_layout(MFVideoFormat_RGB32, size, Some(31)).is_none());
        assert!(checked_layout(MFVideoFormat_RGB32, pack(8, 0), None).is_none());
        assert!(checked_layout(MFVideoFormat_NV12, size, None).is_none());
        assert!(rows_fit(0, 40, 32, 2, 72));
        assert!(rows_fit(40, -40, 32, 2, 72));
        assert!(!rows_fit(39, -40, 32, 2, 72));
        assert!(!rows_fit(0, 40, 32, 2, 71));
        assert!(!rows_fit(0, 40, 32, 2, 0));
    }

    /// Copy a sample's pixels into `out` as tightly packed top-down BGRA.
    fn pixels_into(
        sample: &IMFSample,
        cam: &Opened,
        out: &mut Vec<u8>,
    ) -> windows::core::Result<()> {
        let (w, h) = (cam.width as usize, cam.height as usize);
        let row = w * 4;
        out.clear();
        // SAFETY: each buffer stays locked while its rows are copied, and the copies stay
        // within the locked scanlines (2D) or the reported buffer length.
        unsafe {
            let buffer = sample.ConvertToContiguousBuffer()?;
            if let Ok(flat) = buffer.cast::<IMF2DBuffer2>() {
                if (flat.GetContiguousLength()? as usize) < row * h {
                    return Err(Error::from(E_FAIL));
                }
                let mut row0: *mut u8 = std::ptr::null_mut();
                let mut pitch = 0i32;
                let mut start = std::ptr::null_mut();
                let mut len = 0;
                flat.Lock2DSize(
                    MF2DBuffer_LockFlags_Read,
                    &mut row0,
                    &mut pitch,
                    &mut start,
                    &mut len,
                )?;
                let valid = !start.is_null()
                    && (row0 as usize)
                        .checked_sub(start as usize)
                        .is_some_and(|offset| rows_fit(offset, pitch, row, h, len as usize));
                if valid {
                    copy_rows_into(row0, pitch as isize, w, h, out);
                }
                let _ = flat.Unlock2D();
                if out.is_empty() {
                    return Err(Error::from(E_FAIL));
                }
                return Ok(());
            }
            let mut data: *mut u8 = std::ptr::null_mut();
            let mut len = 0u32;
            buffer.Lock(&mut data, None, Some(addr_of_mut!(len)))?;
            let pitch = cam.stride.unsigned_abs() as usize;
            let offset = if cam.stride < 0 { pitch * (h - 1) } else { 0 };
            if !data.is_null() && rows_fit(offset, cam.stride, row, h, len as usize) {
                if cam.stride < 0 {
                    copy_rows_into(data.add(pitch * (h - 1)), -(pitch as isize), w, h, out);
                } else {
                    copy_rows_into(data, pitch as isize, w, h, out);
                }
            }
            let _ = buffer.Unlock();
            if out.is_empty() {
                return Err(Error::from(E_FAIL));
            }
            Ok(())
        }
    }

    /// Read frames until asked to stop.
    fn pump(cam: &mut Opened, shared: &Shared, size: (u32, u32)) -> Result<(), String> {
        let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        let ended = (MF_SOURCE_READERF_ERROR.0 | MF_SOURCE_READERF_ENDOFSTREAM.0) as u32;
        let changed = MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32;
        let mut raw_buf: Vec<u8> = Vec::new();
        let mut scaled_buf: Vec<u8> = Vec::new();
        let mut scratch = DownscaleScratch::default();
        while !shared.stop.load(Ordering::Relaxed) {
            let mut flags = 0u32;
            let mut stamp = 0i64;
            let mut sample: Option<IMFSample> = None;
            // SAFETY: a synchronous read into locals that outlive the call.
            let read = unsafe {
                cam.reader.ReadSample(
                    stream,
                    0,
                    None,
                    Some(addr_of_mut!(flags)),
                    Some(addr_of_mut!(stamp)),
                    Some(addr_of_mut!(sample)),
                )
            };
            read.map_err(|e| format!("camera read: {e}"))?;
            if flags & ended != 0 {
                return Err("the camera stopped sending frames".into());
            }
            if flags & changed != 0 {
                (cam.width, cam.height, cam.stride) = layout(&cam.reader, stream)?;
            }
            // A gap in the stream, not a frame.
            let Some(sample) = sample else {
                continue;
            };
            let arrived = qpc_now();
            if pixels_into(&sample, cam, &mut raw_buf).is_err() {
                continue;
            }
            let bgra: &[u8] = if size == (cam.width, cam.height) {
                &raw_buf
            } else {
                downscale_into(
                    &raw_buf,
                    cam.width,
                    cam.height,
                    size.0,
                    size.1,
                    &mut scratch,
                    &mut scaled_buf,
                );
                &scaled_buf
            };
            let encoded = match jpeg::encode_bgra(bgra, size.0, size.1) {
                Ok(j) => j,
                Err(e) => {
                    tracing::warn!("camera frame skipped: {e}");
                    continue;
                }
            };
            shared.deliver(stamp, arrived, encoded)?;
        }
        Ok(())
    }

    pub fn run(
        id: Option<&str>,
        shared: &Shared,
        ready: &Sender<Result<(u32, u32), String>>,
    ) -> Result<(), String> {
        let fail = |e: String| {
            let _ = ready.send(Err(e.clone()));
            Err(e)
        };
        let _mf = match startup() {
            Ok(mf) => mf,
            Err(e) => return fail(e),
        };
        let mut cam = match open(id) {
            Ok(c) => c,
            Err(e) => return fail(e),
        };
        let size = fit(cam.width, cam.height);
        let _ = ready.send(Ok(size));
        pump(&mut cam, shared, size)
    }
}

#[cfg(target_os = "macos")]
#[path = "mac.rs"]
mod imp;

#[cfg(not(any(windows, target_os = "macos")))]
mod imp {
    use super::{Camera, Shared};
    use std::sync::mpsc::Sender;

    pub fn list() -> Result<Vec<Camera>, String> {
        Ok(Vec::new())
    }

    pub fn run(
        _id: Option<&str>,
        _shared: &Shared,
        ready: &Sender<Result<(u32, u32), String>>,
    ) -> Result<(), String> {
        let e = "camera capture is Windows-only".to_string();
        let _ = ready.send(Err(e.clone()));
        Err(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(width: u32, height: u32, fps: f64) -> Format {
        Format { width, height, fps }
    }

    #[test]
    fn picks_the_widest_fitting_fast_format_near_30_fps() {
        let offered = [
            f(640, 480, 30.0),
            f(1280, 720, 30.0),
            f(960, 540, 60.0),
            f(960, 540, 30.0),
            f(1920, 1080, 5.0),
        ];
        assert_eq!(choose_format(&offered), Some(3));
        // Nothing fits: the narrowest fast one, to scale down.
        let big = [f(1920, 1080, 30.0), f(1280, 720, 30.0), f(1280, 720, 10.0)];
        assert_eq!(choose_format(&big), Some(1));
        // Only slow formats: still one of them.
        assert_eq!(choose_format(&[f(640, 480, 15.0)]), Some(0));
        assert_eq!(choose_format(&[]), None);
        // 23.976 fps counts as fast.
        let film = [f(640, 480, 23.976), f(800, 600, 15.0)];
        assert_eq!(choose_format(&film), Some(0));
    }

    #[test]
    fn large_frames_fit_the_stored_width_with_even_sides() {
        assert_eq!(fit(640, 480), (640, 480));
        assert_eq!(fit(1280, 720), (960, 540));
        assert_eq!(fit(1920, 1080), (960, 540));
        let (w, h) = fit(1000, 751);
        assert_eq!(w, MAX_WIDTH);
        assert!(h.is_multiple_of(2));
    }

    #[test]
    fn downscaling_averages_each_area() {
        // 2×2 to 1×1: the mean of the four pixels.
        let src = [
            0, 0, 0, 255, 100, 0, 0, 255, 0, 200, 0, 255, 100, 200, 40, 255,
        ];
        assert_eq!(downscale(&src, 2, 2, 1, 1), vec![50, 100, 10, 255]);
        // 4×1 to 2×1 keeps left and right apart.
        let row = [
            10, 10, 10, 255, 30, 30, 30, 255, 200, 0, 0, 255, 100, 0, 0, 255,
        ];
        assert_eq!(
            downscale(&row, 4, 1, 2, 1),
            vec![20, 20, 20, 255, 150, 0, 0, 255]
        );
        // Fractional 4×1 -> 3×1 (mirrors 1280→960 4:3 ratio): exact area-weighted means
        // [0.75*0 + 0.25*100 = 25, 0.5*100 + 0.5*200 = 150, 0.25*200 + 0.75*240 = 230].
        let frac = [
            0, 0, 0, 255, 100, 100, 100, 255, 200, 200, 200, 255, 240, 240, 240, 255,
        ];
        assert_eq!(
            downscale(&frac, 4, 1, 3, 1),
            vec![25, 25, 25, 255, 150, 150, 150, 255, 230, 230, 230, 255]
        );
    }

    #[test]
    fn frames_reach_the_track_only_once_recording() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("camera.vcam");
        let shared = Shared {
            stop: AtomicBool::new(false),
            frames: AtomicU64::new(0),
            latest: Mutex::new(None),
            sink: Mutex::new(None),
        };
        // Previewing: the frame is the latest, nothing is written.
        shared.deliver(0, 0, b"a".to_vec()).unwrap();
        let latest = shared.latest.lock().unwrap().clone();
        assert_eq!(latest.unwrap().as_slice(), b"a");
        assert_eq!(shared.close().unwrap(), 0);
        // Recording, on a clock that started at counter 1000 ticking 1000/s: a frame
        // arriving at counter 1500 lands at 0.5 s.
        let clock = Clock {
            start_qpc: 1_000,
            freq: 1_000,
        };
        *shared.sink() = Some(Sink {
            writer: TrackWriter::create(&path).unwrap(),
            clock,
            pin: Pin::default(),
        });
        shared.deliver(5_000_000, 1_500, b"b".to_vec()).unwrap();
        shared.deliver(5_333_333, 1_533, b"c".to_vec()).unwrap();
        assert_eq!(shared.close().unwrap(), 2);
        let track = crate::TrackReader::open(&path).unwrap();
        assert_eq!(track.len(), 2);
        assert!((track.time(0).unwrap() - 0.5).abs() < 1e-9);
        assert_eq!(track.read(1).unwrap(), b"c");
    }

    #[test]
    fn a_terminal_camera_error_still_closes_the_usable_track() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("camera.vcam");
        let (tx, done) = mpsc::channel();
        let recorder = CameraRecorder {
            shared: Arc::new(Shared {
                stop: AtomicBool::new(false),
                frames: AtomicU64::new(0),
                latest: Mutex::new(None),
                sink: Mutex::new(None),
            }),
            done: Some(done),
            size: (2, 2),
        };
        recorder
            .record(
                &path,
                Clock {
                    start_qpc: 0,
                    freq: 1000,
                },
            )
            .unwrap();
        recorder.shared.deliver(0, 0, vec![1]).unwrap();
        tx.send(Err("disconnected".into())).unwrap();
        assert_eq!(recorder.finish().unwrap_err(), "disconnected");
        assert_eq!(crate::TrackReader::open(&path).unwrap().len(), 1);
    }

    #[test]
    fn timestamps_are_tied_to_the_first_arrival_and_retied_after_a_jump() {
        let mut pin = Pin::default();
        // Camera clock at 100 s; the frame arrived 0.5 s into the recording.
        assert!((pin.place(1_000_000_000, 0.5) - 0.5).abs() < 1e-9);
        // Steady stamps keep their spacing even if arrival jitters.
        assert!((pin.place(1_000_333_333, 0.56) - 0.533_333_3).abs() < 1e-6);
        // The camera clock restarted: tie again.
        assert!((pin.place(10_000, 2.0) - 2.0).abs() < 1e-9);
    }
}
