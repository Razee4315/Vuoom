//! Display capture through DXGI Desktop Duplication.
//!
//! Preferred over Windows Graphics Capture for displays because it honors
//! `WDA_EXCLUDEFROMCAPTURE` on Windows 10 as well as 11: Vuoom's recording panel can sit over
//! the recorded area and still stay out of the frames. (On Windows 10, WGC records such a
//! window as a black box, while Duplication shows what's behind it; both verified on
//! hardware.) Duplication doesn't draw the pointer, so when a take keeps the real pointer it
//! is drawn here from the shape Windows reports ([`crate::pointer`]).
//!
//! Frames arrive only when the screen changes, as with WGC. Each change is copied on the GPU
//! into one staging texture kept for the whole take, and the duplication's frame goes straight
//! back to Windows. When the frame-rate cap allows the next frame, only the rows that changed
//! since the last one (from Duplication's dirty and move rectangles) are read back to the CPU,
//! so typing or a moving pointer costs a sliver of the screen, not all of it. Each frame out
//! says which rows those were ([`CapturedFrame::dirty`]), so the frame store compresses only
//! that sliver too, and is filled into a buffer the consumer handed back rather than a fresh
//! allocation.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TrySendError};
use std::time::Duration;

use vuoom_input::Clock;
use windows::core::Interface;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11 as d3d;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_FORMAT_B8G8R8A8_UNORM,
    DXGI_FORMAT_B8G8R8A8_UNORM_SRGB, DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIFactory1, IDXGIOutput6, IDXGIOutputDuplication,
    DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_MOVE_RECT, DXGI_OUTDUPL_POINTER_SHAPE_INFO,
};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, OpenInputDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS,
};
use windows_capture::dxgi_duplication_api::{
    DxgiDuplicationApi, DxgiDuplicationFormat, DxgiDuplicationFrame, Error as DupError,
};
use windows_capture::monitor::Monitor;

use crate::capture::{clamp_region, CaptureOptions, CapturedFrame, CropRegion, Output};
use crate::pointer::{self, PointerShape, ShapeKind};

/// How long one acquire waits for a change before checking for a stop request (ms).
const ACQUIRE_MS: u32 = 100;
/// Pause before reopening a duplication that was lost (the secure desktop is up, a display
/// mode is changing).
const REOPEN_WAIT: Duration = Duration::from_millis(250);
/// How often reopening is tried, with the user's desktop showing, before the display counts
/// as gone (unplugged, or switched to a mode that can't be recorded this way).
const REOPEN_TRIES: u32 = 20;
/// The shortest pause (seconds) after the consumer's queue was found full.
const BACKOFF_MIN: f64 = 1.0 / 120.0;

/// Open a duplication of `monitor`, if Desktop Duplication can record it: the display must
/// hang off the device's adapter (not always so on hybrid-GPU laptops) and be unrotated
/// (a rotated display's desktop image arrives unrotated).
///
/// A display with HDR on is left to Windows Graphics Capture too: the Duplication mode used
/// here hands over the HDR desktop in 8 bits with nothing mapping it down to normal
/// brightness, where WGC gets a picture Windows has already converted.
fn open(monitor: Monitor) -> Result<DxgiDuplicationApi, String> {
    if hdr_on(&monitor) {
        return Err("the display is in HDR mode".into());
    }
    // Only 8-bit BGRA, which is what the frames are read as: with more formats on offer, a
    // fullscreen game hands over its own (red and blue the other way round, or floats).
    let dup = DxgiDuplicationApi::new_options(monitor, &[DxgiDuplicationFormat::Bgra8])
        .map_err(|e| e.to_string())?;
    let rotation = dup.duplication_desc().Rotation;
    if rotation != DXGI_MODE_ROTATION_IDENTITY && rotation != DXGI_MODE_ROTATION_UNSPECIFIED {
        return Err("the display is rotated".into());
    }
    Ok(dup)
}

/// Whether Windows is running `monitor` in HDR. Anything that can't be found out counts as
/// no: an older Windows without these interfaces has no HDR desktop to speak of.
fn hdr_on(monitor: &Monitor) -> bool {
    let wanted = HMONITOR(monitor.as_raw_hmonitor());
    // SAFETY: plain COM calls; every interface is owned by a smart pointer here.
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return false;
        };
        let adapters = (0..).map_while(|a| factory.EnumAdapters1(a).ok());
        for adapter in adapters {
            let outputs = (0..).map_while(|o| adapter.EnumOutputs(o).ok());
            for output in outputs {
                if output.GetDesc().is_ok_and(|d| d.Monitor == wanted) {
                    return output
                        .cast::<IDXGIOutput6>()
                        .and_then(|o| o.GetDesc1())
                        .is_ok_and(|d| d.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020);
                }
            }
        }
    }
    false
}

/// The display called `name`, looked up afresh: after a display change the old handle may not
/// stand for it any more.
fn find(name: &str) -> Option<Monitor> {
    let monitors = Monitor::enumerate().ok()?;
    monitors
        .into_iter()
        .find(|m| m.device_name().is_ok_and(|n| n == name))
}

/// Whether the user's own desktop is showing, and not the lock screen or a "do you want to
/// allow this app" prompt. Those can't be recorded by anyone, for as long as they are up.
fn desktop_showing() -> bool {
    // SAFETY: the handle is closed right away and used for nothing else.
    unsafe {
        OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS)
            .is_ok_and(|desktop| CloseDesktop(desktop).is_ok())
    }
}

/// Whether Desktop Duplication can record `monitor` (opens a duplication and releases it).
#[must_use]
pub fn available(monitor: Monitor) -> bool {
    open(monitor).is_ok()
}

/// The pointer as the latest frames reported it.
#[derive(Default)]
struct Pointer {
    visible: bool,
    /// Top-left of the pointer image, in desktop-image pixels.
    x: i32,
    y: i32,
    shape: Option<PointerShape>,
}

impl Pointer {
    /// Take in a frame's pointer news: the position when it moved, the image when it changed.
    fn update(&mut self, dup: &IDXGIOutputDuplication, info: &DXGI_OUTDUPL_FRAME_INFO) {
        if info.LastMouseUpdateTime != 0 {
            self.visible = info.PointerPosition.Visible.as_bool();
            self.x = info.PointerPosition.Position.x;
            self.y = info.PointerPosition.Position.y;
        }
        let size = info.PointerShapeBufferSize;
        if size == 0 {
            return;
        }
        let mut data = vec![0u8; size as usize];
        let mut required = 0u32;
        let mut shape = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        // SAFETY: the buffer holds exactly the size this frame reported for the shape.
        let got = unsafe {
            dup.GetFramePointerShape(size, data.as_mut_ptr().cast(), &mut required, &mut shape)
        };
        if got.is_ok() {
            if let Some(kind) = ShapeKind::from_dxgi(shape.Type) {
                self.shape = Some(PointerShape {
                    kind,
                    width: shape.Width,
                    height: shape.Height,
                    pitch: shape.Pitch,
                    data,
                });
            }
        }
    }
}

/// What one attempt to take a frame came to.
enum Outcome {
    Frame(CapturedFrame),
    /// Nothing changed (or only the pointer moved while it isn't drawn).
    Nothing,
    /// The duplication must be reopened: a desktop switch, a display mode change, or a
    /// graphics driver that was reset (then with what went wrong).
    Lost(Option<String>),
}

/// The CPU-readable copy of the recorded area: a staging texture the size of the crop, kept
/// for the whole capture. Each new desktop image copies its changed rows into it on the GPU;
/// the CPU reads back only those rows, and only when the next frame is due.
pub(super) struct Readback {
    device: d3d::ID3D11Device,
    context: d3d::ID3D11DeviceContext,
    texture: d3d::ID3D11Texture2D,
    width: u32,
    height: u32,
}

impl Readback {
    pub(super) fn new(
        device: &d3d::ID3D11Device,
        context: &d3d::ID3D11DeviceContext,
        source: &d3d::D3D11_TEXTURE2D_DESC,
        width: u32,
        height: u32,
    ) -> Result<Self, String> {
        let desc = d3d::D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Usage: d3d::D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: d3d::D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
            ..*source
        };

        let mut texture = None;
        // SAFETY: a plain texture description; the out-pointer lives for the call.
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }
            .map_err(|e| e.to_string())?;
        let texture = texture.ok_or("no staging texture")?;
        Ok(Self {
            context: context.clone(),
            device: device.clone(),
            texture,
            width,
            height,
        })
    }

    /// The size of the picture it holds.
    pub(super) fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Whether this readback fits a crop of `width`×`height` on `frame`'s device.
    pub(super) fn fits(&self, device: &d3d::ID3D11Device, width: u32, height: u32) -> bool {
        self.width == width && self.height == height && self.device == *device
    }

    /// GPU copy of rows `rows` of the crop at (`x0`, `y0`) of `frame` into the readback.
    pub(super) fn copy(&self, texture: &d3d::ID3D11Texture2D, x0: u32, y0: u32, rows: (u32, u32)) {
        let src = d3d::D3D11_BOX {
            left: x0,
            top: y0 + rows.0,
            front: 0,
            right: x0 + self.width,
            bottom: y0 + rows.1,
            back: 1,
        };
        let (dst, tex) = (&self.texture, texture);
        // SAFETY: both textures live for the call and the box lies inside the source frame.
        unsafe {
            self.context
                .CopySubresourceRegion(dst, 0, 0, rows.0, 0, tex, 0, Some(&src));
            // Start the copy now: left queued, the GPU would only begin when the read below
            // asks for it, and the capture thread would wait out the whole copy of a 4K frame.
            self.context.Flush();
        }
    }

    /// Read rows `rows` into `out` (a tightly packed BGRA image of the crop's size).
    pub(super) fn read(&self, rows: (u32, u32), out: &mut [u8]) -> Result<(), String> {
        let mut mapped = d3d::D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: the staging texture was created CPU-readable; it is unmapped below.
        unsafe {
            self.context
                .Map(&self.texture, 0, d3d::D3D11_MAP_READ, 0, Some(&mut mapped))
        }
        .map_err(|e| e.to_string())?;
        struct Mapping<'a>(&'a Readback);
        impl Drop for Mapping<'_> {
            fn drop(&mut self) {
                // SAFETY: created immediately after a successful Map on this texture.
                unsafe { self.0.context.Unmap(&self.0.texture, 0) };
            }
        }
        let _mapping = Mapping(self);
        let row = self.width as usize * 4;
        let pitch = mapped.RowPitch as usize;
        let (y0, y1) = (rows.0 as usize, rows.1 as usize);
        if y0 >= y1 {
            return Ok(());
        }
        if pitch == row {
            let byte_start = y0 * row;
            let byte_len = (y1 - y0) * row;
            // SAFETY: `pitch == row` so rows `y0..y1` are tightly contiguous in the mapped
            // staging texture and `y1 <= self.height`.
            let src = unsafe {
                std::slice::from_raw_parts(mapped.pData.cast::<u8>().add(byte_start), byte_len)
            };
            out[byte_start..byte_start + byte_len].copy_from_slice(src);
        } else {
            for y in y0..y1 {
                // SAFETY: the mapping spans `height` rows of `RowPitch` bytes, each holding at
                // least `row` bytes of pixels, and `y` is below `height`.
                let src = unsafe {
                    std::slice::from_raw_parts(mapped.pData.cast::<u8>().add(y * pitch), row)
                };
                out[y * row..(y + 1) * row].copy_from_slice(src);
            }
        }
        Ok(())
    }
}

/// The rows (top, bottom) of the crop at (`x0`, `y0`, `w`, `h`) this frame changed, from the
/// dirty and move rectangles Duplication reports. `None` when nothing inside the crop
/// changed; all rows when the rectangles can't be read. Reuses caller-owned metadata buffers.
fn changed_rows(
    dup: &IDXGIOutputDuplication,
    info: &DXGI_OUTDUPL_FRAME_INFO,
    (x0, y0, w, h): (u32, u32, u32, u32),
    moves: &mut Vec<DXGI_OUTDUPL_MOVE_RECT>,
    dirty: &mut Vec<RECT>,
    spans: &mut Vec<RECT>,
) -> Option<(u32, u32)> {
    let all = Some((0, h));
    let size = info.TotalMetadataBufferSize;
    if size == 0 {
        return all;
    }
    spans.clear();
    let moves_len = size as usize / std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>() + 1;
    if moves.len() < moves_len {
        moves.resize(moves_len, DXGI_OUTDUPL_MOVE_RECT::default());
    }
    let mut used = 0u32;
    let bytes = (moves_len * std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>()) as u32;
    // SAFETY: `moves` holds at least `moves_len` elements (`bytes` bytes); Duplication writes
    // at most that many.
    if unsafe { dup.GetFrameMoveRects(bytes, moves.as_mut_ptr(), &mut used) }.is_err() {
        return all;
    }
    let n = (used as usize / std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>()).min(moves_len);
    spans.extend(moves.iter().take(n).map(|m| m.DestinationRect));
    let dirty_len = size as usize / std::mem::size_of::<RECT>() + 1;
    if dirty.len() < dirty_len {
        dirty.resize(dirty_len, RECT::default());
    }
    let bytes = (dirty_len * std::mem::size_of::<RECT>()) as u32;
    // SAFETY: `dirty` holds at least `dirty_len` elements (`bytes` bytes).
    if unsafe { dup.GetFrameDirtyRects(bytes, dirty.as_mut_ptr(), &mut used) }.is_err() {
        return all;
    }
    let n = (used as usize / std::mem::size_of::<RECT>()).min(dirty_len);
    spans.extend(dirty.iter().take(n));
    let (left, right) = (x0 as i32, (x0 + w) as i32);
    let (top, bottom) = (y0 as i32, (y0 + h) as i32);
    let mut band: Option<(u32, u32)> = None;
    for &r in spans.iter() {
        if r.right <= left || r.left >= right || r.bottom <= top || r.top >= bottom {
            continue;
        }
        let a = (r.top.max(top) - top) as u32;
        let b = (r.bottom.min(bottom) - top) as u32;
        band = Some(union(band, (a, b)));
    }
    band
}

/// Two row spans as one (the rows of both).
fn union(a: Option<(u32, u32)>, b: (u32, u32)) -> (u32, u32) {
    a.map_or(b, |(p, q)| (p.min(b.0), q.max(b.1)))
}

/// Two optional row spans as one.
fn union_opt(a: Option<(u32, u32)>, b: Option<(u32, u32)>) -> Option<(u32, u32)> {
    match b {
        Some(b) => Some(union(a, b)),
        None => a,
    }
}

/// The rows of a `height`-row frame a pointer image `rows` tall covers with its top at
/// row `y` (which may be off the frame). `None` when none of it is on the frame.
fn pointer_span(y: i32, rows: u32, height: u32) -> Option<(u32, u32)> {
    let top = i64::from(y).clamp(0, i64::from(height));
    let bottom = (i64::from(y) + i64::from(rows)).clamp(0, i64::from(height));
    (bottom > top).then_some((top as u32, bottom as u32))
}

/// What the next frame out owes for frames that were made but never delivered (the
/// consumer's queue was full): the consumer compares each frame with the last one it GOT,
/// so the rows those lost frames changed have to be reported again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Owed {
    #[default]
    Nothing,
    Rows((u32, u32)),
    /// A lost frame couldn't say what it changed: the next one can't either.
    Everything,
}

impl Owed {
    /// Add a lost frame's changed rows.
    fn add(self, lost: Option<(u32, u32)>) -> Self {
        match (self, lost) {
            (Self::Everything, _) | (_, None) => Self::Everything,
            (Self::Nothing, Some(rows)) => Self::Rows(rows),
            (Self::Rows(owed), Some(rows)) => Self::Rows(union(Some(owed), rows)),
        }
    }

    /// The rows a frame that changed `rows` must report, owing this.
    fn settle(self, rows: Option<(u32, u32)>) -> Option<(u32, u32)> {
        match self {
            Self::Nothing => Some(rows.unwrap_or((0, 0))),
            Self::Rows(owed) => Some(union(rows, owed)),
            Self::Everything => None,
        }
    }
}

/// A running capture's state between frames.
///
/// Every acquired desktop image is copied into [`Readback`] on the GPU right away (cheap) and
/// the duplication frame goes back to Windows at the next acquire, so Windows never waits on
/// us. A frame goes out when the frame-rate cap allows: only then are the rows that changed
/// since the last one read back to the CPU, into a clean copy of the recorded area that the
/// pointer is drawn onto.
struct Pacer {
    clock: Clock,
    crop: Option<CropRegion>,
    cursor: bool,
    /// Seconds between frames (0 = no cap).
    interval: f64,
    /// Pacing clock: when the previous frame was emitted (used only for FPS pacing).
    last_sent: Option<i64>,
    /// Monotonicity guard for emitted frame timestamps (separate from readback/pacing wall clock
    /// so slow CPU readbacks never push the next frame's presentation time forward).
    last_frame_qpc: Option<i64>,
    pointer: Pointer,
    /// Whether a frame with a desktop image has arrived yet. Until one has, the duplication's
    /// image is all black: a fresh duplication often starts with pointer-only frames, and
    /// sending those gave the region picker a black backdrop and takes a black first frame.
    seen_image: bool,
    readback: Option<Readback>,
    /// The recorded area as of the last frame out, tightly packed BGRA, without the pointer.
    clean: Vec<u8>,
    /// Rows copied into `readback` but not yet read into `clean`.
    rows: Option<(u32, u32)>,
    /// Whether the pointer moved (or changed) since the last frame out.
    pointer_moved: bool,
    /// When the newest image not yet sent was presented (0 = none).
    presented: i64,
    /// The crop origin in the desktop image.
    origin: (u32, u32),
    /// The rows the pointer was drawn over in the last frame out: the next one shows the
    /// screen there again, so they changed even if the screen didn't.
    pointer_rows: Option<(u32, u32)>,
    /// Changed rows of frames the consumer never got.
    owed: Owed,
    /// Hold back frames until this time: the consumer's queue was just full, and reading
    /// back a frame it can't take only adds to the load that filled it.
    hold_until: i64,
    /// Whether a frame has gone out yet (the first can't say what changed).
    sent_any: bool,
    /// A buffer to fill the next frame into, when one is at hand.
    spare: Option<Vec<u8>>,
    /// Reusable DXGI metadata buffers hoisted out of [`changed_rows`].
    moves: Vec<DXGI_OUTDUPL_MOVE_RECT>,
    dirty: Vec<RECT>,
    spans: Vec<RECT>,
}

impl Pacer {
    /// Wait for the next change or until a pending frame is due, and send one when it is.
    fn next(&mut self, api: &mut DxgiDuplicationApi, recycle: &Receiver<Vec<u8>>) -> Outcome {
        let wait = self.wait_ms();
        match api.acquire_next_frame(wait) {
            Ok(frame) => {
                if let Err(e) = self.take(&frame) {
                    return Outcome::Lost(Some(e));
                }
            }
            Err(DupError::Timeout) => {}
            Err(DupError::AccessLost) => return Outcome::Lost(None),
            Err(e) => return Outcome::Lost(Some(e.to_string())),
        }
        if self.pending() && self.due() {
            return self.emit(recycle);
        }
        Outcome::Nothing
    }

    /// A frame that was made couldn't be delivered: remember what it changed for the next
    /// one to report, and keep its buffer to fill again.
    fn undelivered(&mut self, frame: CapturedFrame) {
        self.owed = self.owed.add(frame.dirty);
        if !frame.bgra.is_empty() {
            self.spare = Some(frame.bgra);
        }
        let wait = self.interval.max(BACKOFF_MIN) * self.clock.freq() as f64;
        self.hold_until = self.clock.now() + wait as i64;
    }

    /// Whether something changed since the last frame out (including owed rows from a
    /// backpressured `undelivered` frame so the final visible screen state is never lost).
    fn pending(&self) -> bool {
        self.seen_image
            && (self.rows.is_some()
                || self.pointer_moved
                || !matches!(self.owed, Owed::Nothing)
                || self.last_sent.is_none())
    }

    /// Whether the frame-rate cap allows a frame now.
    fn due(&self) -> bool {
        let Some(last) = self.last_sent else {
            return true;
        };
        let now = self.clock.now();
        now >= self.hold_until && self.clock.seconds_between(last, now) >= self.interval
    }

    /// How long the next acquire may wait: until a pending frame is due (honoring both the
    /// FPS interval and backoff `hold_until` so backoff never spins a CPU core), else `ACQUIRE_MS`.
    fn wait_ms(&self) -> u32 {
        let Some(last) = self.last_sent.filter(|_| self.pending()) else {
            return ACQUIRE_MS;
        };
        let now = self.clock.now();
        let pace_left = self.interval - self.clock.seconds_between(last, now);
        let hold_left = if now < self.hold_until {
            self.clock.seconds_between(now, self.hold_until)
        } else {
            0.0
        };
        let left = pace_left.max(hold_left);
        ((left * 1000.0).ceil().max(0.0) as u32).min(ACQUIRE_MS)
    }

    /// Take in one acquired frame: the pointer news, and the changed rows on the GPU.
    fn take(&mut self, frame: &DxgiDuplicationFrame<'_>) -> Result<(), String> {
        let info = *frame.frame_info();
        if self.cursor {
            self.pointer.update(frame.duplication(), &info);
            self.pointer_moved |= info.LastMouseUpdateTime != 0;
        }
        if info.LastPresentTime == 0 {
            return Ok(());
        }
        let format = frame.texture_desc().Format;
        if format != DXGI_FORMAT_B8G8R8A8_UNORM && format != DXGI_FORMAT_B8G8R8A8_UNORM_SRGB {
            return Err(format!("unexpected pixel format {}", format.0));
        }
        self.seen_image = true;
        self.presented = info.LastPresentTime;
        let (w, h) = (frame.width(), frame.height());
        let (x0, y0, cw, ch) = match self.crop {
            Some(r) => clamp_region(r, w, h),
            None => (0, 0, w, h),
        };
        let fits = |r: &Readback| r.fits(frame.device(), cw, ch);
        let fresh = !self.readback.as_ref().is_some_and(fits);
        if fresh {
            self.readback = Some(Readback::new(
                frame.device(),
                frame.device_context(),
                frame.texture_desc(),
                cw,
                ch,
            )?);
            self.clean = vec![0; cw as usize * ch as usize * 4];
            self.rows = None;
            // A new size: the next frame is new all over, whatever it reports.
            self.pointer_rows = None;
            self.owed = Owed::Everything;
        }
        let moved = self.origin != (x0, y0);
        self.origin = (x0, y0);
        let rows = if fresh || moved {
            Some((0, ch))
        } else {
            changed_rows(
                frame.duplication(),
                &info,
                (x0, y0, cw, ch),
                &mut self.moves,
                &mut self.dirty,
                &mut self.spans,
            )
        };
        if let (Some(rows), Some(rb)) = (rows, self.readback.as_ref()) {
            rb.copy(frame.texture(), x0, y0, rows);
            self.rows = Some(union(self.rows, rows));
        }
        Ok(())
    }

    /// Send the recorded area as it is now, with the pointer drawn when the take keeps it.
    fn emit(&mut self, recycle: &Receiver<Vec<u8>>) -> Outcome {
        let Some(rb) = self.readback.as_ref() else {
            return Outcome::Nothing;
        };
        let screen_rows = self.rows;
        if let Some(rows) = screen_rows {
            if let Err(e) = rb.read(rows, &mut self.clean) {
                return Outcome::Lost(Some(e));
            }
        }
        self.rows = None;
        let (cw, ch) = (rb.width, rb.height);
        let drawn = self.cursor && self.pointer.visible && self.pointer.shape.is_some();
        let was = self.pointer_rows;
        let owed = std::mem::take(&mut self.owed);
        let unchanged = self.sent_any
            && matches!(owed, Owed::Nothing)
            && screen_rows.is_none()
            && !drawn
            && was.is_none();
        let (bgra, pointer_rows) = if unchanged {
            // Zero-copy empty-dirty fast path: no screen rows changed, no pointer was or is
            // drawn, and nothing is owed from a dropped frame, so skip copying `self.clean`.
            (Vec::new(), None)
        } else {
            // Into a buffer the consumer is done with, when there is one: it already has its
            // memory, where a fresh one this size has every page zeroed by the OS on first touch.
            let recycled = self.spare.take().or_else(|| recycle.try_recv().ok());
            let mut bgra = recycled.unwrap_or_default();
            bgra.clear();
            bgra.extend_from_slice(&self.clean);
            let mut pointer_rows = None;
            if let Some(shape) = self.pointer.shape.as_ref().filter(|_| drawn) {
                let (x0, y0) = self.origin;
                let (px, py) = (self.pointer.x - x0 as i32, self.pointer.y - y0 as i32);
                pointer::draw(&mut bgra, cw, ch, px, py, shape);
                pointer_rows = pointer_span(py, shape.rows(), ch);
            }
            (bgra, pointer_rows)
        };
        // What differs from the last frame out: the rows the screen changed, the rows the
        // pointer was over then (they show the screen again) and the rows it is over now.
        self.pointer_rows = pointer_rows;
        let changed = union_opt(union_opt(screen_rows, was), pointer_rows);
        let dirty = if self.sent_any {
            owed.settle(changed)
        } else {
            None
        };
        self.sent_any = true;
        let now = self.clock.now();
        // The present time is read from the same performance counter; trust it only when
        // it's plausibly recent and strictly after the previous frame's presentation time.
        let after_last = self.last_frame_qpc.is_none_or(|t| self.presented > t);
        let recent = (self.presented - now).abs() < self.clock.freq();
        let qpc = if self.presented != 0 && recent && after_last {
            self.presented
        } else {
            self.last_frame_qpc.map_or(now, |prev| now.max(prev + 1))
        };
        self.presented = 0;
        self.pointer_moved = false;
        // Phase-preserving pacing advance: step `last_sent` in exact interval ticks when we
        // woke slightly past the deadline, so millisecond timer rounding doesn't accumulate
        // cumulative drift and lower effective FPS below 60 Hz.
        let step_ticks = (self.interval * self.clock.freq() as f64).round() as i64;
        self.last_sent = Some(match self.last_sent {
            Some(prev)
                if step_ticks > 0 && now >= prev + step_ticks && now < prev + step_ticks * 2 =>
            {
                prev + step_ticks
            }
            _ => now,
        });
        self.last_frame_qpc = Some(qpc);
        Outcome::Frame(CapturedFrame {
            width: cw,
            height: ch,
            bgra,
            qpc,
            dirty,
        })
    }
}

/// Record `monitor` until `stop`, sending frames to `tx` (cropped to `crop`, paced to
/// `opts.max_fps`, with the pointer drawn when `opts.cursor`). Fails, having sent nothing,
/// when Duplication can't record this display; the caller then falls back to WGC. Once
/// frames flow (`started` has been called) it rides out desktop switches by reopening, for as
/// long as the lock screen or a permission prompt is up, and returns when stopped or when the
/// receiver is gone.
///
/// # Errors
/// Returns a message if the duplication can't be opened, or can't be opened again although
/// the user's desktop is back.
pub(crate) fn run(
    monitor: Monitor,
    out: &Output,
    stop: &AtomicBool,
    crop: Option<CropRegion>,
    opts: CaptureOptions,
    started: impl FnOnce(),
) -> Result<(), String> {
    let mut dup = Some(open(monitor)?);
    let name = monitor.device_name().ok();
    started();
    let interval = if opts.max_fps == 0 {
        0.0
    } else {
        1.0 / f64::from(opts.max_fps)
    };
    let mut pacer = Pacer {
        clock: Clock::new(),
        crop,
        cursor: opts.cursor,
        interval,
        last_sent: None,
        last_frame_qpc: None,
        pointer: Pointer::default(),
        seen_image: false,
        readback: None,
        clean: Vec::new(),
        rows: None,
        pointer_moved: false,
        presented: 0,
        origin: (0, 0),
        pointer_rows: None,
        owed: Owed::Nothing,
        hold_until: 0,
        sent_any: false,
        spare: None,
        moves: Vec::new(),
        dirty: Vec::new(),
        spans: Vec::new(),
    };
    let mut retries = 0;
    // How many times in a row the user's desktop wasn't there to reopen.
    let mut away = 0_u32;
    while !stop.load(Ordering::Relaxed) {
        let Some(api) = dup.as_mut() else {
            if retries >= REOPEN_TRIES {
                return Err(format!(
                    "desktop duplication could not recover after {REOPEN_TRIES} attempts"
                ));
            }
            std::thread::park_timeout(REOPEN_WAIT);
            if stop.load(Ordering::Relaxed) {
                break;
            }
            // Behind the lock screen it can't work, however often it is tried. Ending the take
            // there would cost everything recorded after the user is back. Each try sets up the
            // graphics device again, so while it's up (all night, perhaps) few are made.
            let showing = desktop_showing();
            away = if showing { 0 } else { away + 1 };
            if !showing && away % 16 != 1 {
                continue;
            }
            let now = match &name {
                Some(name) => find(name),
                None => Some(monitor),
            };
            dup = now.and_then(|m| open(m).ok());
            if dup.is_some() || showing {
                retries += 1;
            }
            continue;
        };
        match pacer.next(api, &out.recycle) {
            Outcome::Frame(frame) => match out.tx.try_send(frame) {
                Ok(()) => {
                    retries = 0;
                }
                Err(TrySendError::Full(frame)) => {
                    pacer.undelivered(frame);
                    let n = out.dropped.fetch_add(1, Ordering::Relaxed) + 1;
                    if n == 1 || n.is_multiple_of(60) {
                        tracing::warn!("frame drain can't keep up, dropped {n} frame(s) so far");
                    }
                }
                Err(TrySendError::Disconnected(_)) => break,
            },
            Outcome::Nothing => {}
            Outcome::Lost(why) => {
                if let Some(why) = why {
                    tracing::warn!("screen capture interrupted, opening it again: {why}");
                }
                dup = None;
                pacer.readback = None;
                pacer.seen_image = false;
                pacer.rows = None;
                pacer.pointer = Pointer::default();
                pacer.pointer_rows = None;
                pacer.owed = Owed::Everything;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pointer_span_is_clipped_to_the_frame() {
        assert_eq!(pointer_span(10, 32, 100), Some((10, 42)));
        // Hanging off the top and the bottom.
        assert_eq!(pointer_span(-8, 32, 100), Some((0, 24)));
        assert_eq!(pointer_span(90, 32, 100), Some((90, 100)));
        // Off the frame altogether.
        assert_eq!(pointer_span(-40, 32, 100), None);
        assert_eq!(pointer_span(100, 32, 100), None);
    }

    #[test]
    fn a_frame_reports_its_rows_and_what_lost_frames_changed() {
        // Nothing owed: just this frame's rows, or an empty span when nothing changed.
        assert_eq!(Owed::Nothing.settle(Some((5, 9))), Some((5, 9)));
        assert_eq!(Owed::Nothing.settle(None), Some((0, 0)));
        // Two frames were lost: their rows ride along with the next frame's.
        let owed = Owed::Nothing.add(Some((40, 50))).add(Some((2, 4)));
        assert_eq!(owed, Owed::Rows((2, 50)));
        assert_eq!(owed.settle(Some((60, 70))), Some((2, 70)));
        assert_eq!(owed.settle(None), Some((2, 50)));
        // A lost frame that couldn't say what changed: the next can't either, however
        // many more are lost after it.
        let owed = owed.add(None).add(Some((1, 2)));
        assert_eq!(owed, Owed::Everything);
        assert_eq!(owed.settle(Some((5, 9))), None);
    }

    #[test]
    fn row_spans_merge() {
        assert_eq!(union(None, (3, 7)), (3, 7));
        assert_eq!(union(Some((10, 20)), (3, 7)), (3, 20));
        assert_eq!(union_opt(None, None), None);
        assert_eq!(union_opt(Some((1, 2)), None), Some((1, 2)));
        assert_eq!(union_opt(Some((1, 2)), Some((8, 9))), Some((1, 9)));
    }
}
