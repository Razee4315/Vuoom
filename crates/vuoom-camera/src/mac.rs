//! Webcam capture through AVFoundation (macOS).
//!
//! The same shape as the Media Foundation backend: one thread per camera opens the device,
//! picks a native format with [`choose_format`], and every frame (BGRA, asked of the video
//! data output) is scaled to the stored size, encoded as a JPEG and handed to [`Shared`].
//! Frame times are the sample's presentation time (100 ns units, host clock); [`super::Pin`]
//! ties them to the recording clock exactly as on Windows.
//!
//! Needs the Camera permission (`NSCameraUsageDescription`); a denied camera fails with a
//! message the UI shows.

use super::{choose_format, downscale_into, fit, Camera, DownscaleScratch, Format, Shared};
use crate::jpeg;
use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{define_class, msg_send, AllocAnyThread, DefinedClass};
use objc2_av_foundation::{
    AVAuthorizationStatus, AVCaptureConnection, AVCaptureDevice, AVCaptureDeviceDiscoverySession,
    AVCaptureDeviceInput, AVCaptureDevicePosition, AVCaptureDeviceTypeBuiltInWideAngleCamera,
    AVCaptureDeviceTypeContinuityCamera, AVCaptureDeviceTypeExternal, AVCaptureOutput,
    AVCaptureSession, AVCaptureSessionRuntimeErrorNotification, AVCaptureVideoDataOutput,
    AVCaptureVideoDataOutputSampleBufferDelegate, AVMediaTypeVideo,
};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::{
    kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_32BGRA, CVPixelBufferGetBaseAddress,
    CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight, CVPixelBufferGetWidth,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
};
use objc2_foundation::{
    NSArray, NSDictionary, NSNotification, NSNotificationCenter, NSNumber, NSString,
};
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The error a camera reports when macOS hasn't given Vuoom the Camera permission.
pub const PERMISSION_ERROR: &str = "camera-permission";

fn media_video() -> &'static NSString {
    // SAFETY: a framework constant, present on every supported macOS.
    unsafe { AVMediaTypeVideo }.expect("AVMediaTypeVideo")
}

fn discovered() -> Vec<Retained<AVCaptureDevice>> {
    // SAFETY: AVFoundation queries with framework constants.
    unsafe {
        let types = NSArray::from_slice(&[
            AVCaptureDeviceTypeBuiltInWideAngleCamera,
            AVCaptureDeviceTypeExternal,
            AVCaptureDeviceTypeContinuityCamera,
        ]);
        let session =
            AVCaptureDeviceDiscoverySession::discoverySessionWithDeviceTypes_mediaType_position(
                &types,
                Some(media_video()),
                AVCaptureDevicePosition::Unspecified,
            );
        session.devices().to_vec()
    }
}

pub fn list() -> Result<Vec<Camera>, String> {
    // SAFETY: plain property reads.
    Ok(discovered()
        .iter()
        .map(|d| unsafe {
            Camera {
                id: d.uniqueID().to_string(),
                name: d.localizedName().to_string(),
            }
        })
        .collect())
}

/// Whether Vuoom may use the camera, asking (and waiting for the answer) the first time.
fn authorized() -> bool {
    // SAFETY: AVFoundation authorization calls with a framework constant.
    unsafe {
        let status = AVCaptureDevice::authorizationStatusForMediaType(media_video());
        if status == AVAuthorizationStatus::Authorized {
            return true;
        }
        if status != AVAuthorizationStatus::NotDetermined {
            return false;
        }
        let (tx, rx) = std::sync::mpsc::channel::<bool>();
        let block = RcBlock::new(move |granted: Bool| {
            let _ = tx.send(granted.as_bool());
        });
        AVCaptureDevice::requestAccessForMediaType_completionHandler(media_video(), &block);
        rx.recv_timeout(Duration::from_secs(120)).unwrap_or(false)
    }
}

#[derive(Default)]
struct Buffers {
    raw: Vec<u8>,
    scaled: Vec<u8>,
    scratch: DownscaleScratch,
}

impl Buffers {
    fn pixels(&mut self, w: u32, h: u32, size: (u32, u32)) -> &[u8] {
        if (w, h) == size {
            return &self.raw;
        }
        downscale_into(
            &self.raw,
            w,
            h,
            size.0,
            size.1,
            &mut self.scratch,
            &mut self.scaled,
        );
        &self.scaled
    }
}

/// What the frame callback needs. `shared` points at the capture thread's [`Shared`], which
/// outlives every callback: `run` detaches the delegate and drains its queue before
/// returning.
struct Sink {
    shared: *const Shared,
    buffers: RefCell<Buffers>,
    failed: Arc<AtomicBool>,
    size: (u32, u32),
    clock: vuoom_input::Clock,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements.
    #[unsafe(super(NSObject))]
    #[name = "VuoomCameraOutput"]
    #[ivars = Sink]
    struct CameraOutput;

    unsafe impl NSObjectProtocol for CameraOutput {}

    unsafe impl AVCaptureVideoDataOutputSampleBufferDelegate for CameraOutput {
        #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
        fn did_output(
            &self,
            _output: &AVCaptureOutput,
            sample: &CMSampleBuffer,
            _connection: &AVCaptureConnection,
        ) {
            self.ivars().frame(sample);
        }
    }
);

impl Sink {
    fn frame(&self, sample: &CMSampleBuffer) {
        // SAFETY: see the struct docs; `shared` is alive while callbacks can run.
        let shared = unsafe { &*self.shared };
        if shared.stop.load(Ordering::Relaxed) || self.failed.load(Ordering::Acquire) {
            return;
        }
        let arrived = self.clock.now();
        // SAFETY: reads of a live sample buffer.
        let (stamp, image) = unsafe {
            let pts: CMTime = sample.presentation_time_stamp();
            ((pts.seconds() * 1e7) as i64, sample.image_buffer())
        };
        let Some(image) = image else { return };
        // AVFoundation delivers these callbacks on our serial camera queue.
        let mut buffers = self.buffers.borrow_mut();
        let Some((w, h)) = copy_bgra(&image, &mut buffers.raw) else {
            return;
        };
        let px = buffers.pixels(w, h, self.size);
        match jpeg::encode_bgra(px, self.size.0, self.size.1) {
            Ok(j) => {
                if let Err(e) = shared.deliver(stamp, arrived, j) {
                    tracing::warn!("camera track: {e}");
                    self.failed.store(true, Ordering::Release);
                }
            }
            Err(e) => tracing::warn!("camera frame skipped: {e}"),
        }
    }
}

/// A camera frame's pixels, tightly packed BGRA.
fn copy_bgra(image: &objc2_core_video::CVPixelBuffer, out: &mut Vec<u8>) -> Option<(u32, u32)> {
    let flags = CVPixelBufferLockFlags::ReadOnly;
    // SAFETY: lock / read within `stride * h` / unlock of a live pixel buffer.
    unsafe {
        if CVPixelBufferLockBaseAddress(image, flags) != 0 {
            return None;
        }
        let (w, h) = (CVPixelBufferGetWidth(image), CVPixelBufferGetHeight(image));
        let stride = CVPixelBufferGetBytesPerRow(image);
        let base = CVPixelBufferGetBaseAddress(image).cast::<u8>();
        let row = w * 4;
        out.clear();
        if !base.is_null() && stride >= row {
            out.reserve(row * h);
            for y in 0..h {
                out.extend_from_slice(std::slice::from_raw_parts(base.add(y * stride), row));
            }
        }
        CVPixelBufferUnlockBaseAddress(image, flags);
        (out.len() == row * h && w > 0).then_some((w as u32, h as u32))
    }
}

fn select<T>(
    id: Option<&str>,
    find: impl FnOnce(&str) -> Option<T>,
    default: impl FnOnce() -> Option<T>,
) -> Option<T> {
    match id {
        Some(id) => find(id),
        None => default(),
    }
}

fn device(id: Option<&str>) -> Option<Retained<AVCaptureDevice>> {
    // SAFETY: AVFoundation lookups.
    unsafe {
        select(
            id,
            |id| {
                AVCaptureDevice::deviceWithUniqueID(&NSString::from_str(id))
                    .filter(|d| d.isConnected())
            },
            || {
                AVCaptureDevice::defaultDeviceWithMediaType(media_video())
                    .or_else(|| discovered().into_iter().next())
            },
        )
    }
}

/// Pick and apply a native format; returns its size.
fn apply_format(device: &AVCaptureDevice) -> Option<(u32, u32)> {
    // SAFETY: format queries and a configuration lock on an open device.
    unsafe {
        let formats = device.formats().to_vec();
        let described: Vec<Format> = formats
            .iter()
            .map(|f| {
                #[allow(deprecated)]
                let dims =
                    objc2_core_media::CMVideoFormatDescriptionGetDimensions(&f.formatDescription());
                let fps = f
                    .videoSupportedFrameRateRanges()
                    .iter()
                    .map(|r| r.maxFrameRate())
                    .fold(0.0, f64::max);
                Format {
                    width: dims.width.max(0) as u32,
                    height: dims.height.max(0) as u32,
                    fps,
                }
            })
            .collect();
        let pick = choose_format(&described)?;
        let chosen = described[pick];
        if device.lockForConfiguration().is_ok() {
            device.setActiveFormat(&formats[pick]);
            device.unlockForConfiguration();
        }
        Some((chosen.width, chosen.height))
    }
}

// Give a temporary interruption a chance to clear before closing the track.
fn lost(connected: bool, running: bool, idle: Duration) -> bool {
    !connected || (!running && idle >= Duration::from_secs(3))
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
    if !authorized() {
        return fail(PERMISSION_ERROR.into());
    }
    let Some(device) = device(id) else {
        return fail(if id.is_some() {
            "camera unavailable".into()
        } else {
            "no camera found".into()
        });
    };
    let Some((cw, ch)) = apply_format(&device) else {
        return fail("the camera offers no usable format".into());
    };
    let size = fit(cw, ch);
    let queue = DispatchQueue::new("dev.vuoom.camera", None);
    // SAFETY: AVFoundation session setup and control on this thread; the delegate holds a
    // pointer to `shared`, which stays alive until the delegate is detached and its queue
    // drained below.
    unsafe {
        let input = match AVCaptureDeviceInput::deviceInputWithDevice_error(&device) {
            Ok(i) => i,
            Err(e) => return fail(format!("camera unavailable ({})", e.localizedDescription())),
        };
        let session = AVCaptureSession::new();
        if !session.canAddInput(&input) {
            return fail("the camera is in use".into());
        }
        session.addInput(&input);
        let output = AVCaptureVideoDataOutput::new();
        let key: &NSString = &*std::ptr::from_ref(kCVPixelBufferPixelFormatTypeKey).cast();
        let format: Retained<AnyObject> =
            Retained::cast_unchecked(NSNumber::new_u32(kCVPixelFormatType_32BGRA));
        let settings = NSDictionary::<NSString, AnyObject>::from_slices(&[key], &[&*format]);
        output.setVideoSettings(Some(&settings));
        output.setAlwaysDiscardsLateVideoFrames(true);
        let failed = Arc::new(AtomicBool::new(false));
        let delegate = {
            let this = CameraOutput::alloc().set_ivars(Sink {
                shared: std::ptr::from_ref(shared),
                buffers: RefCell::default(),
                failed: Arc::clone(&failed),
                size,
                clock: vuoom_input::Clock::new(),
            });
            let d: Retained<CameraOutput> = msg_send![super(this), init];
            d
        };
        output.setSampleBufferDelegate_queue(
            Some(ProtocolObject::from_ref(&*delegate)),
            Some(&queue),
        );
        if !session.canAddOutput(&output) {
            return fail("the camera can't deliver frames".into());
        }
        session.addOutput(&output);
        let center = NSNotificationCenter::defaultCenter();
        let error = Arc::clone(&failed);
        let handler = RcBlock::new(move |_: std::ptr::NonNull<NSNotification>| {
            error.store(true, Ordering::Release);
        });
        let observer = center.addObserverForName_object_queue_usingBlock(
            Some(AVCaptureSessionRuntimeErrorNotification),
            Some(&session),
            None,
            &handler,
        );
        session.startRunning();
        let _ = ready.send(Ok(size));
        let can_check_interruptions = session.respondsToSelector(objc2::sel!(isInterrupted));
        let mut last_running = Instant::now();
        while !shared.stop.load(Ordering::Relaxed) && !failed.load(Ordering::Acquire) {
            let interrupted = can_check_interruptions && session.isInterrupted();
            let running = session.isRunning() && !interrupted;
            if running {
                last_running = Instant::now();
            }
            if lost(device.isConnected(), running, last_running.elapsed()) {
                failed.store(true, Ordering::Release);
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        session.stopRunning();
        center.removeObserver(observer.as_ref());
        output.setSampleBufferDelegate_queue(None, None);
        // Let any callback already queued finish before `shared` can go away.
        queue.exec_sync(|| {});
        drop(delegate);
        if failed.load(Ordering::Acquire) {
            return Err("it was disconnected or the disk is full".into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scaled_frames_reuse_storage_without_stale_pixels() {
        let mut buffers = Buffers {
            raw: vec![1; 64],
            ..Buffers::default()
        };
        let first = buffers.pixels(4, 4, (2, 2)).as_ptr();
        buffers.raw.fill(7);
        assert_eq!(buffers.pixels(4, 4, (2, 2)), &[7; 16]);
        assert_eq!(buffers.scaled.as_ptr(), first);
        assert_eq!(buffers.pixels(4, 4, (4, 4)), &[7; 64]);
    }

    #[test]
    fn missing_explicit_camera_never_uses_the_default() {
        assert_eq!(select(Some("gone"), |_| None, || Some(1)), None);
        assert_eq!(select(None, |_| None, || Some(1)), Some(1));
    }

    #[test]
    fn brief_interruptions_can_resume_but_disconnects_are_terminal() {
        assert!(!lost(true, false, Duration::from_secs(1)));
        assert!(!lost(true, true, Duration::from_secs(4)));
        assert!(lost(true, false, Duration::from_secs(4)));
        assert!(lost(false, true, Duration::ZERO));
    }
}
