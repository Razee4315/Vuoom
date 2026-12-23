//! macOS audio capture: microphones through Core Audio (`cpal`), everything the Mac plays
//! through ScreenCaptureKit's audio output (macOS 13+, needs the Screen Recording
//! permission, and leaves Vuoom's own sounds out).
//!
//! Same contract as the WASAPI backend: every packet carries the host-clock time of its
//! first sample (the clock the frames and input events use), and the WAV is laid out on the
//! recording timeline with [`super::placement`], so gaps become silence and overlaps are
//! dropped.

use super::{bump_level, placement, Anchor, Device, FloatPcm, Source};
use crate::wav::WavWriter;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, Sender, SyncSender, TrySendError};
use std::sync::Arc;
use std::time::Duration;

/// One block of captured audio: interleaved f32 samples and the host-clock time (ns) of
/// its first frame.
struct Packet {
    samples: Vec<f32>,
    channels: usize,
    ns: i64,
}

struct Packets {
    tx: SyncSender<(Packet, u32)>,
    dropped: Arc<AtomicU32>,
    failed: Arc<AtomicBool>,
}

impl Packets {
    fn send(&self, packet: Packet) {
        // Carry the count with the next good packet so even short gaps land exactly.
        let dropped = self.dropped.load(Ordering::Relaxed);
        if let Err(TrySendError::Full(_)) = self.tx.try_send((packet, dropped)) {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

const OVERRUN: &str = "some sound was lost because the drive was too slow";

/// What keeps a capture running; dropping it stops the capture (never read, only held).
#[allow(dead_code)]
enum Guard {
    Mic(cpal::Stream),
    System(sck::SystemAudio),
}

pub fn list_inputs() -> Result<Vec<Device>, String> {
    use cpal::traits::{DeviceTrait, HostTrait};
    let host = cpal::default_host();
    let default = host.default_input_device().and_then(|d| d.name().ok());
    let devices = host
        .input_devices()
        .map_err(|e| format!("audio devices: {e}"))?;
    Ok(devices
        .filter_map(|d| d.name().ok())
        .map(|name| Device {
            is_default: default.as_deref() == Some(name.as_str()),
            id: name.clone(),
            name,
        })
        .collect())
}

/// System sound comes from ScreenCaptureKit, which doesn't need an output device.
pub fn has_output() -> bool {
    true
}

// CPAL 0.16 exposes names on macOS. Never guess between two identical ones.
fn named<T>(mut matches: impl Iterator<Item = T>) -> Result<T, String> {
    let Some(device) = matches.next() else {
        return Err("microphone unavailable (choose another microphone)".into());
    };
    if matches.next().is_some() {
        return Err("microphone unavailable (choose the system default)".into());
    }
    Ok(device)
}

fn mic(id: Option<&str>, tx: Packets) -> Result<(Guard, u32), String> {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    let host = cpal::default_host();
    let device = match id {
        Some(id) => named(
            host.input_devices()
                .map_err(|e| format!("audio devices: {e}"))?
                .filter(|d| d.name().is_ok_and(|n| n == id)),
        )?,
        None => host.default_input_device().ok_or("no microphone found")?,
    };
    let config = device
        .default_input_config()
        .map_err(|e| format!("microphone format: {e}"))?;
    let rate = config.sample_rate().0;
    let channels = usize::from(config.channels());
    let clock = vuoom_input::Clock::new();
    // The capture instant: now, less how long ago the device took the first sample.
    let stamp = move |info: &cpal::InputCallbackInfo| {
        let t = info.timestamp();
        let latency = t.callback.duration_since(&t.capture).unwrap_or_default();
        clock.now() - latency.as_nanos() as i64
    };
    let failed = Arc::clone(&tx.failed);
    let err = move |e: cpal::StreamError| {
        tracing::warn!("microphone stream: {e}");
        failed.store(true, Ordering::Release);
    };
    let stream_config = config.config();
    let stream = match config.sample_format() {
        cpal::SampleFormat::F32 => device.build_input_stream(
            &stream_config,
            move |data: &[f32], info: &_| {
                tx.send(Packet {
                    samples: data.to_vec(),
                    channels,
                    ns: stamp(info),
                });
            },
            err,
            None,
        ),
        cpal::SampleFormat::I16 => device.build_input_stream(
            &stream_config,
            move |data: &[i16], info: &_| {
                tx.send(Packet {
                    samples: data.iter().map(|&s| f32::from(s) / 32768.0).collect(),
                    channels,
                    ns: stamp(info),
                });
            },
            err,
            None,
        ),
        cpal::SampleFormat::I32 => device.build_input_stream(
            &stream_config,
            move |data: &[i32], info: &_| {
                tx.send(Packet {
                    samples: data.iter().map(|&s| s as f32 / 2_147_483_648.0).collect(),
                    channels,
                    ns: stamp(info),
                });
            },
            err,
            None,
        ),
        other => return Err(format!("unsupported microphone format ({other})")),
    }
    .map_err(|e| format!("microphone unavailable ({e})"))?;
    stream
        .play()
        .map_err(|e| format!("microphone start: {e}"))?;
    Ok((Guard::Mic(stream), rate))
}

pub fn run(
    source: &Source,
    out: Option<PathBuf>,
    anchor: Anchor,
    stop: &AtomicBool,
    level: &AtomicU32,
    ready: &Sender<Result<(), String>>,
) -> Result<super::CaptureOutcome, String> {
    // Roughly half a second of 10 ms callbacks, without blocking the audio thread.
    let (tx, rx) = sync_channel(64);
    let dropped = Arc::new(AtomicU32::new(0));
    let failed = Arc::new(AtomicBool::new(false));
    let tx = Packets {
        tx,
        dropped: Arc::clone(&dropped),
        failed: Arc::clone(&failed),
    };
    let started = match source {
        Source::Mic(id) => mic(id.as_deref(), tx),
        Source::System => sck::SystemAudio::start(tx).map(|s| (Guard::System(s), sck::RATE)),
    };
    let (guard, rate) = match started {
        Ok(s) => s,
        Err(e) => {
            let _ = ready.send(Err(e.clone()));
            return Err(e);
        }
    };
    let out_ch = source.out_channels();
    let mut writer = match out.map(|p| WavWriter::create(&p, rate, out_ch)) {
        Some(Ok(w)) => Some(w),
        Some(Err(e)) => {
            let _ = ready.send(Err(e.clone()));
            return Err(e);
        }
        None => None,
    };
    let _ = ready.send(Ok(()));
    let mut guard = Some(guard);
    let failure = pump(
        &rx,
        &failed,
        &mut guard,
        stop,
        level,
        writer.as_mut(),
        anchor,
        rate,
        out_ch,
    );
    drop(guard);
    let failure = failure.or_else(|| {
        failed
            .load(Ordering::Acquire)
            .then(|| "the audio device was disconnected".into())
    });
    let lost = dropped.load(Ordering::Relaxed);
    if lost > 0 {
        tracing::warn!(lost, "audio packets dropped");
    }
    let failure = failure.or_else(|| (lost > 0).then(|| OVERRUN.into()));
    match writer {
        Some(w) => Ok(super::outcome(source, w.finish()?, failure)),
        None => Ok(super::CaptureOutcome::default()),
    }
}

/// Lay packets onto the timeline until `stop`. Stops the audio producer first on shutdown so
/// healthy low-latency mics (<10 ms packets) can never keep `pump` spinning indefinitely.
#[allow(clippy::too_many_arguments)]
fn pump(
    rx: &Receiver<(Packet, u32)>,
    failed: &AtomicBool,
    guard: &mut Option<Guard>,
    stop: &AtomicBool,
    level: &AtomicU32,
    mut writer: Option<&mut WavWriter>,
    anchor: Anchor,
    rate: u32,
    out_ch: u16,
) -> Option<String> {
    use std::sync::mpsc::RecvTimeoutError;
    let mut pcm = FloatPcm::default();
    let mut first = true;
    let mut previous_drops = 0;
    let mut drain_deadline: Option<std::time::Instant> = None;
    loop {
        if guard.is_some() && (stop.load(Ordering::Relaxed) || failed.load(Ordering::Acquire)) {
            // Stop the producer first so no further packets arrive while we drain.
            let _ = guard.take();
            drain_deadline = Some(std::time::Instant::now() + Duration::from_millis(500));
        }
        let (packet, dropped) = if let Some(deadline) = drain_deadline {
            if std::time::Instant::now() >= deadline {
                return rx.try_recv().is_ok().then(|| OVERRUN.into());
            }
            match rx.try_recv() {
                Ok(p) => p,
                Err(_) => return None,
            }
        } else {
            match rx.recv_timeout(Duration::from_millis(10)) {
                Ok(p) => p,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    failed.store(true, Ordering::Release);
                    return None;
                }
            }
        };
        let samples = pcm.convert(&packet.samples, packet.channels, out_ch);
        bump_level(level, crate::mix::peak(samples));
        let Some(w) = writer.as_deref_mut() else {
            continue;
        };
        // Anchor times are in 100 ns units of the counter (how WASAPI reports it).
        let t = anchor.seconds_to((packet.ns.max(0) / 100) as u64);
        let target = (t * f64::from(rate)).round() as i64;
        let gap = dropped != previous_drops;
        previous_drops = dropped;
        let (pad, skip) = placement(target, w.frames(), first || gap, rate);
        if pad > 0 {
            if let Err(e) = w.write_silence(pad) {
                return Some(e);
            }
        }
        let from = (skip as usize * usize::from(out_ch)).min(samples.len());
        if from < samples.len() {
            first = false;
            if let Err(e) = w.write(&samples[from..]) {
                return Some(e);
            }
        }
    }
}

/// System sound through a ScreenCaptureKit stream that only asks for audio.
mod sck {
    use super::{Packet, Packets};
    use block2::RcBlock;
    use dispatch2::DispatchQueue;
    use objc2::rc::Retained;
    use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
    use objc2::{define_class, msg_send, AllocAnyThread, DefinedClass};
    use objc2_core_audio_types::{AudioBuffer, AudioStreamBasicDescription};
    use objc2_core_media::{CMBlockBuffer, CMSampleBuffer, CMTime};
    use objc2_foundation::{NSArray, NSError};
    use objc2_screen_capture_kit::{
        SCContentFilter, SCShareableContent, SCStream, SCStreamConfiguration, SCStreamDelegate,
        SCStreamOutput, SCStreamOutputType, SCWindow,
    };
    use std::sync::atomic::Ordering;
    use std::sync::mpsc::channel;
    use std::time::Duration;

    /// The rate ScreenCaptureKit is asked for (the mixer's output rate: no resampling).
    pub const RATE: u32 = 48_000;
    const NON_INTERLEAVED: u32 = 1 << 5; // kAudioFormatFlagIsNonInterleaved
    const FLOAT: u32 = 1 << 0; // kAudioFormatFlagIsFloat

    struct Sendable<T>(T);
    // SAFETY: retained SCK objects handed over from a completion handler.
    unsafe impl<T> Send for Sendable<T> {}

    fn describe(err: *mut NSError) -> String {
        if err.is_null() {
            "unknown error".into()
        } else {
            // SAFETY: a live NSError for the handler's duration.
            unsafe { &*err }.localizedDescription().to_string()
        }
    }

    /// An `AudioBufferList` with room for up to eight channels.
    #[repr(C)]
    struct Buffers {
        count: u32,
        buffers: [AudioBuffer; 8],
    }

    define_class!(
        // SAFETY: NSObject has no subclassing requirements.
        #[unsafe(super(NSObject))]
        #[name = "VuoomSystemAudioOutput"]
        #[ivars = Packets]
        struct AudioOutput;

        unsafe impl NSObjectProtocol for AudioOutput {}

        unsafe impl SCStreamDelegate for AudioOutput {
            #[unsafe(method(stream:didStopWithError:))]
            fn stream_stopped(&self, _stream: &SCStream, error: &NSError) {
                tracing::warn!("system audio stopped: {}", error.localizedDescription());
                self.ivars().failed.store(true, Ordering::Release);
            }
        }

        unsafe impl SCStreamOutput for AudioOutput {
            #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
            fn stream_did_output(
                &self,
                _stream: &SCStream,
                sample: &CMSampleBuffer,
                kind: SCStreamOutputType,
            ) {
                if kind != SCStreamOutputType::Audio {
                    return;
                }
                if let Some(packet) = read(sample) {
                    self.ivars().send(packet);
                }
            }
        }
    );

    /// Decode one audio sample buffer (float, interleaved or planar) to a packet.
    fn read(sample: &CMSampleBuffer) -> Option<Packet> {
        // SAFETY: reads of a live sample buffer; the block buffer keeps the data alive
        // while the slices are read, and is released at the end.
        unsafe {
            let format = sample.format_description()?;
            #[allow(deprecated)]
            let asbd: *const AudioStreamBasicDescription =
                objc2_core_media::CMAudioFormatDescriptionGetStreamBasicDescription(&format);
            let asbd = asbd.as_ref()?;
            if asbd.mFormatFlags & FLOAT == 0 || asbd.mBitsPerChannel != 32 {
                return None;
            }
            let channels = asbd.mChannelsPerFrame.max(1) as usize;
            let mut list = Buffers {
                count: 0,
                buffers: [AudioBuffer {
                    mNumberChannels: 0,
                    mDataByteSize: 0,
                    mData: std::ptr::null_mut(),
                }; 8],
            };
            // CoreMedia wants the list's exact size: ask first, then fill.
            let mut needed = 0usize;
            let _ = sample.audio_buffer_list_with_retained_block_buffer(
                &mut needed,
                std::ptr::null_mut(),
                0,
                None,
                None,
                0,
                std::ptr::null_mut(),
            );
            if needed == 0 || needed > std::mem::size_of::<Buffers>() {
                return None;
            }
            let mut block: *mut CMBlockBuffer = std::ptr::null_mut();
            let status = sample.audio_buffer_list_with_retained_block_buffer(
                std::ptr::null_mut(),
                std::ptr::from_mut(&mut list).cast(),
                needed,
                None,
                None,
                0,
                &mut block,
            );
            if status != 0 {
                return None;
            }
            let block = std::ptr::NonNull::new(block)
                .map(|b| objc2_core_foundation::CFRetained::from_raw(b));
            let n = (list.count as usize).min(8);
            let slice = |b: &AudioBuffer| {
                if b.mData.is_null() {
                    &[][..]
                } else {
                    std::slice::from_raw_parts(b.mData.cast::<f32>(), b.mDataByteSize as usize / 4)
                }
            };
            let samples = if asbd.mFormatFlags & NON_INTERLEAVED != 0 && n > 1 {
                let planes: Vec<&[f32]> = list.buffers[..n].iter().map(slice).collect();
                let frames = planes.iter().map(|p| p.len()).min().unwrap_or(0);
                let mut out = Vec::with_capacity(frames * n);
                for f in 0..frames {
                    out.extend(planes.iter().map(|p| p[f]));
                }
                out
            } else {
                slice(&list.buffers[0]).to_vec()
            };
            drop(block);
            let channels = if asbd.mFormatFlags & NON_INTERLEAVED != 0 {
                n.max(1)
            } else {
                channels
            };
            let pts: CMTime = sample.presentation_time_stamp();
            let ns = (pts.seconds() * 1e9) as i64;
            Some(Packet {
                samples,
                channels,
                ns,
            })
        }
    }

    /// A running system-sound capture; dropping it stops the stream.
    pub struct SystemAudio {
        stream: Retained<SCStream>,
        _output: Retained<AudioOutput>,
        _queue: dispatch2::DispatchRetained<DispatchQueue>,
    }

    fn wait(call: impl FnOnce(&block2::DynBlock<dyn Fn(*mut NSError)>)) -> Result<(), String> {
        let (tx, rx) = channel::<Result<(), String>>();
        let block = RcBlock::new(move |err: *mut NSError| {
            let _ = tx.send(if err.is_null() {
                Ok(())
            } else {
                Err(describe(err))
            });
        });
        call(&block);
        rx.recv_timeout(Duration::from_secs(6))
            .unwrap_or_else(|_| Err("ScreenCaptureKit did not answer".into()))
    }

    impl SystemAudio {
        pub fn start(tx: Packets) -> Result<Self, String> {
            if !objc2_core_graphics::CGPreflightScreenCaptureAccess() {
                return Err(
                    "Recording the Mac's sound needs the Screen Recording permission".into(),
                );
            }
            let (ctx, crx) = channel::<Result<Sendable<Retained<SCShareableContent>>, String>>();
            let block = RcBlock::new(move |c: *mut SCShareableContent, e: *mut NSError| {
                // SAFETY: a live content object when non-null.
                let got = unsafe { Retained::retain(c) };
                let _ = ctx.send(got.map(Sendable).ok_or_else(|| describe(e)));
            });
            // SAFETY: the block outlives the call (SCK copies it).
            unsafe {
                SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
                    true, true, &block,
                );
            }
            let content = crx
                .recv_timeout(Duration::from_secs(6))
                .map_err(|_| "ScreenCaptureKit did not answer".to_string())??
                .0;
            // SAFETY: SCK construction and control; the output and queue outlive the stream.
            unsafe {
                let display = content
                    .displays()
                    .firstObject()
                    .ok_or("no display to attach system sound to")?;
                let none = NSArray::<SCWindow>::new();
                let filter = SCContentFilter::initWithDisplay_excludingWindows(
                    SCContentFilter::alloc(),
                    &display,
                    &none,
                );
                let config = SCStreamConfiguration::new();
                // Audio is all that's wanted: the smallest, slowest picture possible.
                config.setWidth(2);
                config.setHeight(2);
                config.setMinimumFrameInterval(CMTime::new(1, 1));
                config.setQueueDepth(3);
                config.setCapturesAudio(true);
                config.setSampleRate(RATE as isize);
                config.setChannelCount(2);
                config.setExcludesCurrentProcessAudio(true);
                let output = {
                    let this = AudioOutput::alloc().set_ivars(tx);
                    let o: Retained<AudioOutput> = msg_send![super(this), init];
                    o
                };
                let queue = DispatchQueue::new("dev.vuoom.system-audio", None);
                let stream = SCStream::initWithFilter_configuration_delegate(
                    SCStream::alloc(),
                    &filter,
                    &config,
                    Some(ProtocolObject::from_ref(&*output)),
                );
                // A screen output too, so the stream has somewhere to drop its frames
                // instead of logging each one.
                for kind in [SCStreamOutputType::Audio, SCStreamOutputType::Screen] {
                    stream
                        .addStreamOutput_type_sampleHandlerQueue_error(
                            ProtocolObject::from_ref(&*output),
                            kind,
                            Some(&queue),
                        )
                        .map_err(|e| e.localizedDescription().to_string())?;
                }
                wait(|b| stream.startCaptureWithCompletionHandler(Some(b)))?;
                Ok(Self {
                    stream,
                    _output: output,
                    _queue: queue,
                })
            }
        }
    }

    impl Drop for SystemAudio {
        fn drop(&mut self) {
            // SAFETY: stopping our own running stream.
            if let Err(e) =
                wait(|b| unsafe { self.stream.stopCaptureWithCompletionHandler(Some(b)) })
            {
                tracing::warn!("system audio stop: {e}");
                self._output.ivars().failed.store(true, Ordering::Release);
            }
            // Finish callbacks already on the serial queue before draining packets.
            self._queue.exec_sync(|| {});
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_queue_marks_the_next_good_packet() {
        let (tx, rx) = sync_channel(1);
        let packets = Packets {
            tx,
            failed: Arc::new(AtomicBool::new(false)),
            dropped: Arc::new(AtomicU32::new(0)),
        };
        let packet = |ns| Packet {
            samples: vec![0.5],
            channels: 1,
            ns,
        };
        packets.send(packet(1));
        packets.send(packet(2));
        assert_eq!(rx.try_recv().unwrap().1, 0);
        packets.send(packet(3));
        let (last, dropped) = rx.try_recv().unwrap();
        assert_eq!((last.ns, dropped), (3, 1));
    }

    #[test]
    fn an_overrun_places_even_a_short_gap_before_the_next_packet() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("audio.wav");
        let mut writer = WavWriter::create(&path, 48_000, 1).unwrap();
        let (tx, rx) = sync_channel(2);
        for (ns, dropped) in [(0, 0), (1_000_000, 1)] {
            let packet = Packet {
                samples: vec![0.5],
                channels: 1,
                ns,
            };
            assert!(tx.try_send((packet, dropped)).is_ok());
        }
        drop(tx);
        let failed = AtomicBool::new(false);
        let result = pump(
            &rx,
            &failed,
            &mut None,
            &AtomicBool::new(false),
            &AtomicU32::new(0),
            Some(&mut writer),
            Anchor {
                start_qpc: 0,
                freq: 1_000_000_000,
            },
            48_000,
            1,
        );
        assert!(result.is_none());
        assert!(failed.load(Ordering::Acquire));
        assert_eq!(writer.finish().unwrap(), 49);
    }

    #[test]
    fn an_explicit_mic_must_have_one_match() {
        assert_eq!(named([1].into_iter()), Ok(1));
        assert!(named(std::iter::empty::<i32>()).is_err());
        assert!(named([1, 2].into_iter()).is_err());
    }
}
