//! MP4 (H.264 + AAC) export on macOS through `AVAssetWriter`.
//!
//! The same surface as the Windows Media Foundation encoder, and the same picture: frames
//! are converted to NV12 with the shared BT.709 studio-range [`super::rgba_to_nv12`] and the
//! file is tagged BT.709, so an export looks identical on both platforms. VideoToolbox does
//! the encoding (the hardware encoder on Apple Silicon): High profile, average bitrate from
//! [`super::bitrate`], a keyframe every two seconds. The soundtrack is AAC, 48 kHz stereo,
//! 192 kbps, fed 16-bit PCM; if the writer won't take it the file is written without one.
//!
//! The writer is not real-time: every append waits for its input to be ready, which is
//! what keeps a 4K export from queueing frames in memory faster than they are encoded.
//! It also interleaves the tracks, holding video back until about a second more audio has
//! arrived; the export feeds the soundtrack [`super::AUDIO_LEAD_SECS`] ahead and calls
//! [`Mp4Encoder::end_audio`] once it is all written, so neither track waits on the other.

use super::{bitrate, pixels_to_nv12_strided};
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_av_foundation::{
    AVAssetWriter, AVAssetWriterInput, AVAssetWriterInputPixelBufferAdaptor, AVAssetWriterStatus,
    AVFileTypeMPEG4, AVMediaTypeAudio, AVMediaTypeVideo, AVVideoAllowFrameReorderingKey,
    AVVideoAverageBitRateKey, AVVideoCodecKey, AVVideoCodecTypeH264, AVVideoColorPrimariesKey,
    AVVideoColorPrimaries_ITU_R_709_2, AVVideoColorPropertiesKey, AVVideoCompressionPropertiesKey,
    AVVideoExpectedSourceFrameRateKey, AVVideoHeightKey, AVVideoMaxKeyFrameIntervalKey,
    AVVideoProfileLevelH264HighAutoLevel, AVVideoProfileLevelH264MainAutoLevel,
    AVVideoProfileLevelKey, AVVideoTransferFunctionKey, AVVideoTransferFunction_ITU_R_709_2,
    AVVideoWidthKey, AVVideoYCbCrMatrixKey, AVVideoYCbCrMatrix_ITU_R_709_2,
};
use objc2_core_audio_types::AudioStreamBasicDescription;
use objc2_core_foundation::CFRetained;
use objc2_core_media::{
    CMAudioFormatDescription, CMBlockBuffer, CMFormatDescription, CMSampleBuffer, CMTime,
};
use objc2_core_video::{
    kCVPixelBufferHeightKey, kCVPixelBufferPixelFormatTypeKey, kCVPixelBufferWidthKey,
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, CVPixelBuffer, CVPixelBufferLockFlags,
};
use objc2_foundation::{NSDictionary, NSNumber, NSString, NSURL};
use std::cell::RefCell;
use std::path::Path;
use std::ptr::NonNull;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

/// The soundtrack's sample rate (the mixer's output rate).
const AUDIO_RATE: u32 = 48_000;

/// How long an append may wait for its input to be ready before the export gives up.
const READY_WAIT: Duration = Duration::from_secs(20);

fn ns(s: &str) -> Retained<NSString> {
    NSString::from_str(s)
}

/// A framework string constant as an `NSString` key (they are all present on macOS 14+).
fn key(k: Option<&'static NSString>) -> &'static NSString {
    k.expect("AVFoundation constant missing")
}

/// Any object as a plain `AnyObject` (for dictionary values).
fn any<T: objc2::Message>(r: Retained<T>) -> Retained<AnyObject> {
    // SAFETY: every Objective-C object is an AnyObject.
    unsafe { Retained::cast_unchecked(r) }
}

fn num(v: f64) -> Retained<AnyObject> {
    any(NSNumber::new_f64(v))
}

fn int(v: i64) -> Retained<AnyObject> {
    any(NSNumber::new_i64(v))
}

fn obj(s: &NSString) -> Retained<AnyObject> {
    any(NSString::from_str(&s.to_string()))
}

fn dict(
    pairs: Vec<(&NSString, Retained<AnyObject>)>,
) -> Retained<NSDictionary<NSString, AnyObject>> {
    let keys: Vec<&NSString> = pairs.iter().map(|(k, _)| *k).collect();
    let values: Vec<&AnyObject> = pairs.iter().map(|(_, v)| &**v).collect();
    NSDictionary::from_slices(&keys, &values)
}

fn dict_obj(d: Retained<NSDictionary<NSString, AnyObject>>) -> Retained<AnyObject> {
    any(d)
}

fn writer_error(writer: &AVAssetWriter) -> String {
    // SAFETY: a plain property read.
    unsafe { writer.error() }.map_or_else(
        || "the writer failed".into(),
        |e| e.localizedDescription().to_string(),
    )
}

/// A streaming H.264/MP4 encoder: feed RGBA frames in order, then [`Mp4Encoder::finish`].
pub struct Mp4Encoder {
    writer: Retained<AVAssetWriter>,
    video: Retained<AVAssetWriterInput>,
    adaptor: Retained<AVAssetWriterInputPixelBufferAdaptor>,
    audio: Option<(
        Retained<AVAssetWriterInput>,
        CFRetained<CMAudioFormatDescription>,
    )>,
    w: u32,
    h: u32,
    fps: u32,
    /// Whether the soundtrack has been marked finished (see [`Self::end_audio`]).
    audio_ended: std::cell::Cell<bool>,
    /// Last submitted CVPixelBuffer, retained for zero-copy [`Self::write_repeat`].
    last_pixel_buffer: RefCell<Option<CFRetained<CVPixelBuffer>>>,
    /// Buffered stereo PCM16 samples coalesced to ~4096 frames before submitting to AAC.
    audio_pending: RefCell<(u64, Vec<i16>)>,
}

impl Mp4Encoder {
    /// Create the writer for `path`: H.264 out, NV12 in, and with `audio` an AAC track (the
    /// file is video-only if that can't be set up, see [`Self::has_audio`]). Falls back from
    /// High profile to Main profile for older Intel Mac hardware encoders.
    pub fn new(
        path: &Path,
        w: u32,
        h: u32,
        fps: u32,
        quality: u8,
        audio: bool,
    ) -> Result<Self, String> {
        Self::with_profile(path, w, h, fps, quality, audio, true)
            .or_else(|_| Self::with_profile(path, w, h, fps, quality, audio, false))
    }

    /// Software fallback entry point (mirrors Windows API; VideoToolbox handles fallback).
    pub fn new_software(
        path: &Path,
        w: u32,
        h: u32,
        fps: u32,
        quality: u8,
        audio: bool,
    ) -> Result<Self, String> {
        Self::with_profile(path, w, h, fps, quality, audio, false)
    }

    pub fn is_hardware(&self) -> bool {
        false
    }

    fn with_profile(
        path: &Path,
        w: u32,
        h: u32,
        fps: u32,
        quality: u8,
        audio: bool,
        high_profile: bool,
    ) -> Result<Self, String> {
        if w < 2 || h < 2 || !w.is_multiple_of(2) || !h.is_multiple_of(2) {
            return Err(format!("MP4 needs even dimensions, got {w}x{h}"));
        }
        // AVAssetWriter refuses to replace a file.
        let _ = std::fs::remove_file(path);
        let url = NSURL::fileURLWithPath(&ns(&path.to_string_lossy()));
        let fps = fps.max(1);
        // SAFETY: AVFoundation object construction with well-formed settings dictionaries.
        unsafe {
            let writer =
                AVAssetWriter::assetWriterWithURL_fileType_error(&url, key(AVFileTypeMPEG4))
                    .map_err(|e| e.localizedDescription().to_string())?;
            writer.setShouldOptimizeForNetworkUse(true);

            let profile = if high_profile {
                AVVideoProfileLevelH264HighAutoLevel
            } else {
                AVVideoProfileLevelH264MainAutoLevel
            };
            let compression = dict(vec![
                (
                    key(AVVideoAverageBitRateKey),
                    int(i64::from(bitrate(w, h, fps, quality))),
                ),
                (key(AVVideoProfileLevelKey), obj(key(profile))),
                (key(AVVideoMaxKeyFrameIntervalKey), int(i64::from(fps * 2))),
                (key(AVVideoExpectedSourceFrameRateKey), int(i64::from(fps))),
                // No B-frames: VideoToolbox then holds a few frames instead of dozens, and
                // the writer's audio/video interleaving never waits on the encoder.
                (
                    key(AVVideoAllowFrameReorderingKey),
                    any(NSNumber::new_bool(false)),
                ),
            ]);
            let color = dict(vec![
                (
                    key(AVVideoColorPrimariesKey),
                    obj(key(AVVideoColorPrimaries_ITU_R_709_2)),
                ),
                (
                    key(AVVideoTransferFunctionKey),
                    obj(key(AVVideoTransferFunction_ITU_R_709_2)),
                ),
                (
                    key(AVVideoYCbCrMatrixKey),
                    obj(key(AVVideoYCbCrMatrix_ITU_R_709_2)),
                ),
            ]);
            let settings = dict(vec![
                (key(AVVideoCodecKey), obj(key(AVVideoCodecTypeH264))),
                (key(AVVideoWidthKey), int(i64::from(w))),
                (key(AVVideoHeightKey), int(i64::from(h))),
                (key(AVVideoCompressionPropertiesKey), dict_obj(compression)),
                (key(AVVideoColorPropertiesKey), dict_obj(color)),
            ]);
            let video = AVAssetWriterInput::assetWriterInputWithMediaType_outputSettings(
                key(AVMediaTypeVideo),
                Some(&settings),
            );
            video.setExpectsMediaDataInRealTime(false);
            let cf = |k: &objc2_core_foundation::CFString| -> &NSString {
                // SAFETY: CFString and NSString are toll-free bridged.
                &*std::ptr::from_ref(k).cast::<NSString>()
            };
            let source = dict(vec![
                (
                    cf(kCVPixelBufferPixelFormatTypeKey),
                    int(i64::from(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange)),
                ),
                (cf(kCVPixelBufferWidthKey), int(i64::from(w))),
                (cf(kCVPixelBufferHeightKey), int(i64::from(h))),
            ]);
            let adaptor = AVAssetWriterInputPixelBufferAdaptor::assetWriterInputPixelBufferAdaptorWithAssetWriterInput_sourcePixelBufferAttributes(
                &video,
                Some(&source),
            );
            if !writer.canAddInput(&video) {
                return Err("the MP4 writer won't take an H.264 track of this size".into());
            }
            writer.addInput(&video);

            let audio = if audio {
                Self::audio_input(&writer)
            } else {
                None
            };
            if !writer.startWriting() {
                return Err(writer_error(&writer));
            }
            writer.startSessionAtSourceTime(CMTime::new(0, 1));
            tracing::info!(
                "MP4 encoder ready: {w}x{h} at {fps} fps, high_profile={high_profile}, audio={}",
                audio.is_some()
            );
            Ok(Self {
                writer,
                video,
                adaptor,
                audio,
                w,
                h,
                fps,
                audio_ended: std::cell::Cell::new(false),
                last_pixel_buffer: RefCell::new(None),
                audio_pending: RefCell::new((0, Vec::new())),
            })
        }
    }

    /// The AAC input and the PCM format fed to it, or `None` if the writer won't take it.
    unsafe fn audio_input(
        writer: &AVAssetWriter,
    ) -> Option<(
        Retained<AVAssetWriterInput>,
        CFRetained<CMAudioFormatDescription>,
    )> {
        const AAC: u32 = u32::from_be_bytes(*b"aac ");
        let settings = dict(vec![
            (&ns("AVFormatIDKey"), int(i64::from(AAC))),
            (&ns("AVSampleRateKey"), num(f64::from(AUDIO_RATE))),
            (&ns("AVNumberOfChannelsKey"), int(2)),
            (&ns("AVEncoderBitRateKey"), int(192_000)),
        ]);
        // SAFETY: as in `new`.
        unsafe {
            let input = AVAssetWriterInput::assetWriterInputWithMediaType_outputSettings(
                key(AVMediaTypeAudio),
                Some(&settings),
            );
            input.setExpectsMediaDataInRealTime(false);
            if !writer.canAddInput(&input) {
                tracing::warn!("MP4 writer won't take an AAC track; exporting without sound");
                return None;
            }
            let format = pcm_format()?;
            writer.addInput(&input);
            Some((input, format))
        }
    }

    /// Whether the file carries a soundtrack.
    pub fn has_audio(&self) -> bool {
        self.audio.is_some()
    }

    /// Wait until `input` takes more data (or the writer fails).
    fn wait_ready(
        &self,
        input: &AVAssetWriterInput,
        cancel: Option<&AtomicBool>,
    ) -> Result<(), String> {
        let start = Instant::now();
        // SAFETY: plain property reads.
        unsafe {
            while !input.isReadyForMoreMediaData() {
                if let Some(flag) = cancel {
                    super::check_cancel(flag)?;
                }
                if self.writer.status() == AVAssetWriterStatus::Failed {
                    return Err(writer_error(&self.writer));
                }
                if start.elapsed() > READY_WAIT {
                    return Err("the video encoder stopped taking frames".into());
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        Ok(())
    }

    /// Acquire a pooled `CVPixelBuffer`, lock it, let `fill` write directly into its strided
    /// Y and UV planes (zero intermediate plane buffer), unlock, tag BT.709, and append.
    fn write_planes_with(
        &self,
        index: u32,
        fill: impl FnOnce(&mut [u8], usize, &mut [u8], usize),
    ) -> Result<(), String> {
        let (w, h) = (self.w as usize, self.h as usize);
        self.wait_ready(&self.video, None)?;
        // SAFETY: the pool's buffer is locked while its strided planes are written within
        // bounds, unlocked before tagging/submission, and retained only after unlock.
        unsafe {
            let pool = self
                .adaptor
                .pixelBufferPool()
                .ok_or_else(|| writer_error(&self.writer))?;
            let mut out: *mut CVPixelBuffer = std::ptr::null_mut();
            let status = objc2_core_video::CVPixelBufferPool::create_pixel_buffer(
                None,
                &pool,
                NonNull::from(&mut out),
            );
            if status != 0 || out.is_null() {
                return Err(format!("no pixel buffer for frame {index} ({status})"));
            }
            let buffer: CFRetained<CVPixelBuffer> =
                CFRetained::from_raw(NonNull::new_unchecked(out));
            let flags = CVPixelBufferLockFlags(0);
            let lock_status = objc2_core_video::CVPixelBufferLockBaseAddress(&buffer, flags);
            if lock_status != 0 {
                return Err(format!(
                    "lock pixel buffer for frame {index} ({lock_status})"
                ));
            }
            let y_base =
                objc2_core_video::CVPixelBufferGetBaseAddressOfPlane(&buffer, 0).cast::<u8>();
            let y_stride = objc2_core_video::CVPixelBufferGetBytesPerRowOfPlane(&buffer, 0);
            let uv_base =
                objc2_core_video::CVPixelBufferGetBaseAddressOfPlane(&buffer, 1).cast::<u8>();
            let uv_stride = objc2_core_video::CVPixelBufferGetBytesPerRowOfPlane(&buffer, 1);
            let ok_planes =
                !y_base.is_null() && !uv_base.is_null() && y_stride >= w && uv_stride >= w;
            if ok_planes {
                let y_slice = std::slice::from_raw_parts_mut(y_base, y_stride * h);
                let uv_slice = std::slice::from_raw_parts_mut(uv_base, uv_stride * (h / 2));
                fill(y_slice, y_stride, uv_slice, uv_stride);
            }
            objc2_core_video::CVPixelBufferUnlockBaseAddress(&buffer, flags);
            if !ok_planes {
                return Err(format!("invalid pixel buffer planes for frame {index}"));
            }
            tag_bt709(&buffer);
            let at = CMTime::new(i64::from(index), self.fps as i32);
            if !self
                .adaptor
                .appendPixelBuffer_withPresentationTime(&buffer, at)
            {
                return Err(format!(
                    "encode frame {index}: {}",
                    writer_error(&self.writer)
                ));
            }
            *self.last_pixel_buffer.borrow_mut() = Some(buffer);
        }
        Ok(())
    }

    fn write_pixels<const BGRA: bool>(&self, pixels: &[u8], index: u32) -> Result<(), String> {
        let (w, h) = (self.w as usize, self.h as usize);
        if pixels.len() != w * h * 4 {
            return Err("frame is not the encoder's size".into());
        }
        self.write_planes_with(index, |y, y_stride, uv, uv_stride| {
            pixels_to_nv12_strided::<BGRA>(pixels, w * 4, w, h, y, y_stride, uv, uv_stride);
        })
    }

    /// Encode one RGBA frame of exactly the encoder's size (tightly packed rows), converting
    /// directly into the locked `CVPixelBuffer`'s strided Y/UV planes.
    #[allow(dead_code)]
    pub fn write_rgba(&self, rgba: &[u8], index: u32) -> Result<(), String> {
        self.write_pixels::<false>(rgba, index)
    }

    /// Encode one BGRA frame directly into the locked `CVPixelBuffer`'s strided Y/UV planes
    /// (zero intermediate RGBA swizzle and zero intermediate NV12 buffer copy).
    pub fn write_bgra(&self, bgra: &[u8], index: u32) -> Result<(), String> {
        self.write_pixels::<true>(bgra, index)
    }

    /// Encode one tightly packed NV12 frame (`w * h` Y bytes followed by `w * h / 2` UV bytes)
    /// directly into a pooled `CVPixelBuffer`.
    pub fn write_nv12(&self, nv12: &[u8], index: u32) -> Result<(), String> {
        let (w, h) = (self.w as usize, self.h as usize);
        let luma = w * h;
        if nv12.len() != luma * 3 / 2 {
            return Err("NV12 frame is not the encoder's size".into());
        }
        let (y_src, uv_src) = nv12.split_at(luma);
        self.write_planes_with(index, |y_dst, y_stride, uv_dst, uv_stride| {
            let copy_plane = |src: &[u8], rows: usize, dst: &mut [u8], stride: usize| {
                if stride == w {
                    dst[..w * rows].copy_from_slice(src);
                } else {
                    for (dst_row, src_row) in dst
                        .chunks_exact_mut(stride)
                        .take(rows)
                        .zip(src.chunks_exact(w))
                    {
                        dst_row[..w].copy_from_slice(src_row);
                    }
                }
            };
            copy_plane(y_src, h, y_dst, y_stride);
            copy_plane(uv_src, h / 2, uv_dst, uv_stride);
        })
    }

    /// Re-emit the previously retained `CVPixelBuffer` at `index` (zero plane copy).
    pub fn write_repeat(&self, index: u32) -> Result<(), String> {
        let last = self.last_pixel_buffer.borrow();
        let Some(buffer) = last.as_ref() else {
            return Err("no previous frame to repeat".into());
        };
        self.wait_ready(&self.video, None)?;
        // SAFETY: re-appending an immutable, already-unlocked retained CVPixelBuffer.
        unsafe {
            let at = CMTime::new(i64::from(index), self.fps as i32);
            if !self
                .adaptor
                .appendPixelBuffer_withPresentationTime(buffer, at)
            {
                return Err(format!(
                    "encode frame {index}: {}",
                    writer_error(&self.writer)
                ));
            }
        }
        Ok(())
    }

    fn flush_audio_samples(
        &self,
        samples: &[i16],
        start: u64,
        cancel: Option<&AtomicBool>,
    ) -> Result<(), String> {
        let Some((input, format)) = &self.audio else {
            return Ok(());
        };
        if samples.is_empty() {
            return Ok(());
        }
        let frames = samples.len() / 2;
        #[cfg(target_endian = "little")]
        let bytes: &[u8] = unsafe {
            std::slice::from_raw_parts(
                samples.as_ptr().cast::<u8>(),
                std::mem::size_of_val(samples),
            )
        };
        #[cfg(not(target_endian = "little"))]
        let bytes_owned: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        #[cfg(not(target_endian = "little"))]
        let bytes: &[u8] = &bytes_owned;
        self.wait_ready(input, cancel)?;
        // SAFETY: the block buffer owns a copy of `bytes`; the sample buffer retains it.
        unsafe {
            let block = block_buffer(bytes)?;
            let mut out: *mut CMSampleBuffer = std::ptr::null_mut();
            let at = CMTime::new(start as i64, AUDIO_RATE as i32);
            let format: &CMFormatDescription = format;
            #[allow(deprecated)]
            let status = objc2_core_media::CMAudioSampleBufferCreateReadyWithPacketDescriptions(
                None,
                &block,
                format,
                frames as isize,
                at,
                std::ptr::null(),
                NonNull::from(&mut out),
            );
            if status != 0 || out.is_null() {
                return Err(format!("audio buffer ({status})"));
            }
            let sample: CFRetained<CMSampleBuffer> =
                CFRetained::from_raw(NonNull::new_unchecked(out));
            if !input.appendSampleBuffer(&sample) {
                return Err(format!("encode audio: {}", writer_error(&self.writer)));
            }
        }
        Ok(())
    }

    /// Encode interleaved 16-bit stereo samples (48 kHz) starting at output sample frame
    /// `start`. Coalesces small 60 fps chunks (~800 frames) into ~4096-frame batches to cut
    /// per-frame CoreMedia/AAC submission overhead. A no-op when the file has no soundtrack.
    pub fn write_audio(&self, samples: &[i16], start: u64) -> Result<(), String> {
        if self.audio.is_none() || self.audio_ended.get() || samples.is_empty() {
            return Ok(());
        }
        const BATCH_SAMPLES: usize = 4096 * 2; // 4096 stereo frames (~85 ms)
        let mut pending = self.audio_pending.borrow_mut();
        let contiguous = pending.1.is_empty() || pending.0 + (pending.1.len() / 2) as u64 == start;
        if !contiguous {
            let (p_start, p_buf) = (pending.0, std::mem::take(&mut pending.1));
            drop(pending);
            self.flush_audio_samples(&p_buf, p_start, None)?;
            pending = self.audio_pending.borrow_mut();
        }
        if pending.1.is_empty() {
            pending.0 = start;
        }
        pending.1.extend_from_slice(samples);
        if pending.1.len() >= BATCH_SAMPLES {
            let (p_start, p_buf) = (pending.0, std::mem::take(&mut pending.1));
            drop(pending);
            self.flush_audio_samples(&p_buf, p_start, None)?;
        }
        Ok(())
    }

    /// The whole soundtrack has been written. Flushes any coalesced audio samples, then
    /// marks the audio input finished so `AVAssetWriter` lets the remaining video frames
    /// through without waiting on more audio.
    pub fn end_audio(&mut self) -> Result<(), String> {
        self.finish_audio(None)
    }

    fn finish_audio(&self, cancel: Option<&AtomicBool>) -> Result<(), String> {
        if let Some((input, _)) = &self.audio {
            if !self.audio_ended.get() {
                super::flush_pending(&self.audio_pending, |samples, start| {
                    self.flush_audio_samples(samples, start, cancel)
                })?;
                // SAFETY: finishing an input of a writer that is writing.
                unsafe { input.markAsFinished() };
                self.audio_ended.set(true);
            }
        }
        Ok(())
    }

    /// Abort an in-progress export cleanly and stop CoreMedia/VideoToolbox background work.
    pub fn cancel(self) {
        // SAFETY: cancelling a live AVAssetWriter stops background faststart/encode cleanly.
        unsafe { self.writer.cancelWriting() };
    }

    /// Flush the encoder and finalize the MP4 container. Allows up to 10 minutes for large
    /// multi-GB 4K `shouldOptimizeForNetworkUse` rewrites while checking writer failure every 250 ms.
    pub fn finish(self, cancel: &AtomicBool) -> Result<(), String> {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        if let Err(e) = super::check_cancel(cancel).and_then(|()| self.finish_audio(Some(cancel))) {
            self.cancel();
            return Err(e);
        }
        // SAFETY: finishing a writer we began writing on.
        unsafe {
            self.video.markAsFinished();
            let done = RcBlock::new(move || {
                let _ = tx.send(());
            });
            self.writer.finishWritingWithCompletionHandler(&done);
            let started = Instant::now();
            let max_wait = Duration::from_secs(600);
            loop {
                if let Err(e) = super::check_cancel(cancel) {
                    self.cancel();
                    return Err(e);
                }
                match rx.recv_timeout(Duration::from_millis(250)) {
                    Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        let st = self.writer.status();
                        if st == AVAssetWriterStatus::Completed || st == AVAssetWriterStatus::Failed
                        {
                            break;
                        }
                        if started.elapsed() >= max_wait {
                            break;
                        }
                    }
                }
            }
            super::check_cancel(cancel)?;
            if self.writer.status() == AVAssetWriterStatus::Completed {
                Ok(())
            } else {
                Err(writer_error(&self.writer))
            }
        }
    }
}

/// Mark a frame BT.709 (primaries, transfer, matrix) so the encoder and players agree on
/// its colours.
unsafe fn tag_bt709(buffer: &CVPixelBuffer) {
    use objc2_core_video::{
        kCVImageBufferColorPrimariesKey, kCVImageBufferColorPrimaries_ITU_R_709_2,
        kCVImageBufferTransferFunctionKey, kCVImageBufferTransferFunction_ITU_R_709_2,
        kCVImageBufferYCbCrMatrixKey, kCVImageBufferYCbCrMatrix_ITU_R_709_2, CVAttachmentMode,
    };
    // SAFETY: framework constants set as attachments on a live buffer.
    unsafe {
        for (k, v) in [
            (
                kCVImageBufferColorPrimariesKey,
                kCVImageBufferColorPrimaries_ITU_R_709_2,
            ),
            (
                kCVImageBufferTransferFunctionKey,
                kCVImageBufferTransferFunction_ITU_R_709_2,
            ),
            (
                kCVImageBufferYCbCrMatrixKey,
                kCVImageBufferYCbCrMatrix_ITU_R_709_2,
            ),
        ] {
            buffer.set_attachment(k, v, CVAttachmentMode::ShouldPropagate);
        }
    }
}

/// 48 kHz stereo, 16-bit signed interleaved PCM: what the mixer renders.
fn pcm_format() -> Option<CFRetained<CMAudioFormatDescription>> {
    const LPCM: u32 = u32::from_be_bytes(*b"lpcm");
    const SIGNED_INT: u32 = 1 << 2; // kAudioFormatFlagIsSignedInteger
    const PACKED: u32 = 1 << 3; // kAudioFormatFlagIsPacked
    let asbd = AudioStreamBasicDescription {
        mSampleRate: f64::from(AUDIO_RATE),
        mFormatID: LPCM,
        mFormatFlags: SIGNED_INT | PACKED,
        mBytesPerPacket: 4,
        mFramesPerPacket: 1,
        mBytesPerFrame: 4,
        mChannelsPerFrame: 2,
        mBitsPerChannel: 16,
        mReserved: 0,
    };
    let mut out: *const CMAudioFormatDescription = std::ptr::null();
    // SAFETY: a valid ASBD; no layout, cookie or extensions.
    #[allow(deprecated)]
    let status = unsafe {
        objc2_core_media::CMAudioFormatDescriptionCreate(
            None,
            NonNull::from(&asbd),
            0,
            std::ptr::null(),
            0,
            std::ptr::null(),
            None,
            NonNull::from(&mut out),
        )
    };
    if status != 0 || out.is_null() {
        tracing::warn!("PCM format description failed ({status}); exporting without sound");
        return None;
    }
    // SAFETY: a +1 object from a Create call.
    Some(unsafe { CFRetained::from_raw(NonNull::new_unchecked(out.cast_mut())) })
}

/// A block buffer holding a copy of `bytes`.
unsafe fn block_buffer(bytes: &[u8]) -> Result<CFRetained<CMBlockBuffer>, String> {
    const ASSURE_MEMORY_NOW: u32 = 1; // kCMBlockBufferAssureMemoryNowFlag
    let mut out: *mut CMBlockBuffer = std::ptr::null_mut();
    // SAFETY: CoreMedia allocates the memory block itself (NULL block, default allocators).
    #[allow(deprecated)]
    let status = unsafe {
        objc2_core_media::CMBlockBufferCreateWithMemoryBlock(
            None,
            std::ptr::null_mut(),
            bytes.len(),
            None,
            std::ptr::null(),
            0,
            bytes.len(),
            ASSURE_MEMORY_NOW,
            NonNull::from(&mut out),
        )
    };
    if status != 0 || out.is_null() {
        return Err(format!("audio block ({status})"));
    }
    // SAFETY: a +1 object from a Create call.
    let block: CFRetained<CMBlockBuffer> =
        unsafe { CFRetained::from_raw(NonNull::new_unchecked(out)) };
    // SAFETY: copies `bytes.len()` bytes into the block allocated just above.
    #[allow(deprecated)]
    let status = unsafe {
        objc2_core_media::CMBlockBufferReplaceDataBytes(
            NonNull::new_unchecked(bytes.as_ptr().cast_mut().cast()),
            &block,
            0,
            bytes.len(),
        )
    };
    if status != 0 {
        return Err(format!("audio copy ({status})"));
    }
    Ok(block)
}
