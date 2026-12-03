//! Session-side audio: starting a take's captures, turning them into project tracks,
//! carrying the WAVs through bundles and crash recovery, and mixing them for export.
//!
//! Each take stores its audio next to its frames (`mic.wav`, `system.wav`) plus a small
//! `audio.json` recording the counter-clock instant sample 0 belongs to. A track with voice
//! clean-up plays a processed copy cached beside the recording (`mic.denoise.wav`, ...).
//! See `docs/14-Audio.md` and `docs/16-Voice-Cleanup.md`.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Mutex;

use serde::Serialize;
use vuoom_audio::{Anchor, Pcm, Recorder, Source};
use vuoom_project::{output_segments, AudioKind, AudioTrack, Project, SpeedRegion, Trim};

/// Sidecar holding the take's audio anchor (for re-aligning a recovered take).
const AUDIO_META: &str = "audio.json";

/// Which audio the next recording captures.
#[derive(Debug, Clone, Default)]
pub struct AudioChoice {
    pub mic: bool,
    /// Microphone endpoint id; `None` = the system default.
    pub mic_device: Option<String>,
    pub system: bool,
}

/// One microphone, as the recording UI lists it.
#[derive(Debug, Clone, Serialize)]
pub struct InputDevice {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

/// The recording UI's audio options.
#[derive(Debug, Clone, Serialize)]
pub struct AudioDevices {
    pub inputs: Vec<InputDevice>,
    /// Whether system sound can be recorded (a default output device exists).
    pub has_output: bool,
}

/// List microphones (default first) and whether system sound is available.
pub fn devices() -> Result<AudioDevices, String> {
    let inputs = vuoom_audio::list_inputs()?
        .into_iter()
        .map(|d| InputDevice {
            id: d.id,
            name: d.name,
            is_default: d.is_default,
        })
        .collect();
    Ok(AudioDevices {
        inputs,
        has_output: vuoom_audio::has_output(),
    })
}

/// A take's running captures.
pub type Captures = Vec<(AudioKind, Recorder)>;

/// Start the chosen captures for a take stored in `dir`. A source that can't be opened is
/// skipped with a warning: a recording never fails over audio.
pub fn start(choice: &AudioChoice, dir: &Path, anchor: Anchor) -> (Captures, Vec<String>) {
    let mut wanted = Vec::new();
    if choice.mic {
        wanted.push((AudioKind::Mic, Source::Mic(choice.mic_device.clone())));
    }
    if choice.system {
        wanted.push((AudioKind::System, Source::System));
    }
    let mut started = Vec::new();
    let mut failed = Vec::new();
    for (kind, source) in wanted {
        match Recorder::start(source, Some(dir.join(kind.file_name())), anchor) {
            Ok(r) => started.push((kind, r)),
            Err(e) => {
                tracing::warn!("{kind:?} audio not recorded: {e}");
                failed.push(e);
            }
        }
    }
    if !started.is_empty() {
        let meta = serde_json::json!({ "start_qpc": anchor.start_qpc, "freq": anchor.freq });
        let _ = std::fs::write(dir.join(AUDIO_META), meta.to_string());
    }
    (started, failed)
}

/// Stop a take's captures. Returns the tracks that recorded something, and failures.
pub fn finish(captures: Captures) -> (Vec<AudioTrack>, Vec<String>) {
    let mut tracks = Vec::new();
    let mut failed = Vec::new();
    for (kind, rec) in captures {
        match rec.finish() {
            Ok(frames) if frames > 0 => tracks.push(AudioTrack::new(kind)),
            Ok(_) => tracing::warn!("{kind:?} audio captured no samples"),
            Err(e) => {
                tracing::warn!("{kind:?} audio failed: {e}");
                failed.push(e);
            }
        }
    }
    (tracks, failed)
}

/// The user-facing note for audio that couldn't be recorded, if any.
pub fn warning(failed: &[String]) -> Option<String> {
    if failed.is_empty() {
        None
    } else {
        Some(format!("Audio was not recorded: {}.", failed.join("; ")))
    }
}

/// Peak level of the capture of `kind`, if one is running.
pub fn level(captures: &Captures, kind: AudioKind) -> f32 {
    captures
        .iter()
        .find(|(k, _)| *k == kind)
        .map_or(0.0, |(_, r)| r.level())
}

/// Copy the WAVs behind `tracks` from one directory to another (bundle save/open). A
/// cleaned-up copy travels too when there is one, so it needn't be made again.
pub fn copy_tracks(from: &Path, to: &Path, tracks: &[AudioTrack]) -> Result<(), String> {
    for t in tracks {
        let cleaned = t.cleaned_file_name();
        let names = [Some(t.kind.file_name()), cleaned.as_deref()];
        for name in names.into_iter().flatten() {
            let src = from.join(name);
            if src.is_file() {
                std::fs::create_dir_all(to)
                    .and_then(|()| std::fs::copy(&src, to.join(name)))
                    .map_err(|e| format!("audio: {e}"))?;
            }
        }
    }
    Ok(())
}

/// One clean-up at a time: preview and export asking for the same track at once wait for
/// a single pass and share its cached result.
static CLEANING: Mutex<()> = Mutex::new(());

/// A track's audio as it plays: the recording itself or, with voice clean-up on, its
/// processed copy (made on first use and cached beside the recording).
pub fn track_pcm(dir: &Path, t: &AudioTrack) -> Result<Pcm, String> {
    load_audio(dir, t, vuoom_audio::wav::read, |pcm, _| Ok(pcm))
}

fn load_audio<T>(
    dir: &Path,
    t: &AudioTrack,
    open: impl Fn(&Path) -> Result<T, String>,
    cleaned: impl FnOnce(Pcm, Option<&Path>) -> Result<T, String>,
) -> Result<T, String> {
    let raw = dir.join(t.kind.file_name());
    let Some(name) = t.cleaned_file_name() else {
        return open(&raw);
    };
    let cached = dir.join(name);
    let _one = CLEANING.lock().unwrap_or_else(|e| e.into_inner());
    if is_fresh(&cached, &raw) {
        match open(&cached) {
            Ok(pcm) => return Ok(pcm),
            Err(e) => tracing::warn!("cached clean-up unreadable, redoing it: {e}"),
        }
    }
    let pcm = vuoom_audio::clean::clean(&vuoom_audio::wav::read(&raw)?, t.denoise, t.level);
    // Written aside and renamed, so a half-written copy is never mistaken for a cache.
    let part = cached.with_extension("wav.part");
    let saved = (|| {
        let mut writer = vuoom_audio::WavWriter::create(&part, pcm.rate, pcm.channels)?;
        for chunk in pcm.samples.chunks(32 * 1024) {
            writer.write(chunk)?;
        }
        writer.finish()?;
        std::fs::rename(&part, &cached).map_err(|e| e.to_string())
    })();
    if let Err(e) = saved {
        tracing::warn!("{:?} clean-up not cached: {e}", t.kind);
        let _ = std::fs::remove_file(&part);
        return cleaned(pcm, None);
    }
    cleaned(pcm, Some(&cached))
}

/// Join an added take's audio onto a project's: `base` tracks in `base_dir` and `take` tracks
/// in `take_dir`, the take starting at source time `at`. A track only one side has comes
/// through (the other side's stretch is silent); a track both have is joined into one file,
/// with silence over any gap. Returns the project's tracks.
pub fn append(
    base: Vec<AudioTrack>,
    base_dir: &Path,
    take: &[AudioTrack],
    take_dir: &Path,
    at: f64,
) -> Vec<AudioTrack> {
    let mut tracks = base;
    for added in take {
        let (name, from) = (
            added.kind.file_name(),
            take_dir.join(added.kind.file_name()),
        );
        let start = at + added.offset;
        let joined = match tracks.iter().find(|t| t.kind == added.kind) {
            Some(mine) => join_wav(&base_dir.join(name), mine.offset, &from, start),
            None => std::fs::copy(&from, base_dir.join(name))
                .map(|_| ())
                .map_err(|e| e.to_string()),
        };
        match joined {
            Ok(()) if tracks.iter().any(|t| t.kind == added.kind) => {}
            Ok(()) => tracks.push(AudioTrack {
                offset: start,
                ..added.clone()
            }),
            Err(e) => tracing::warn!("{:?} audio of the added take left out: {e}", added.kind),
        }
    }
    tracks
}

/// Rewrite the WAV at `base` (its first sample at source time `base_start`) with the WAV at
/// `take` after it (its first sample at source time `take_start`), silence between them.
fn join_wav(base: &Path, base_start: f64, take: &Path, take_start: f64) -> Result<(), String> {
    let mut pcm = vuoom_audio::wav::read(base)?;
    let next = vuoom_audio::wav::read(take)?;
    if pcm.rate != next.rate || pcm.channels != next.channels {
        return Err("the takes were recorded in different formats".into());
    }
    let frames = ((take_start - base_start) * f64::from(pcm.rate))
        .round()
        .max(0.0) as usize;
    pcm.samples.resize(frames * usize::from(pcm.channels), 0);
    pcm.samples.extend_from_slice(&next.samples);
    let part = base.with_extension("wav.part");
    std::fs::write(&part, vuoom_audio::wav::encode(&pcm)).map_err(|e| e.to_string())?;
    std::fs::rename(&part, base).map_err(|e| e.to_string())
}

/// Whether `cache` exists and was written no earlier than `source` last changed.
fn is_fresh(cache: &Path, source: &Path) -> bool {
    let modified = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    matches!((modified(cache), modified(source)), (Some(c), Some(s)) if c >= s)
}

/// Re-attach a recovered take's audio. A crash leaves only the startup manifest, so tracks
/// are rediscovered from the WAVs on disk; and since a recovered timeline starts at the
/// first frame rather than the original start instant, every track is shifted by the gap.
pub fn recover(dir: &Path, project: &mut Project, first_frame_qpc: i64) {
    if project.audio.is_empty() {
        project.audio = [AudioKind::Mic, AudioKind::System]
            .into_iter()
            .filter(|k| dir.join(k.file_name()).is_file())
            .map(AudioTrack::new)
            .collect();
    }
    let meta = std::fs::read_to_string(dir.join(AUDIO_META))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
    let anchor = meta.and_then(|m| Some((m["start_qpc"].as_i64()?, m["freq"].as_i64()?)));
    if let Some((start_qpc, freq)) = anchor.filter(|&(_, f)| f > 0) {
        let offset = -((first_frame_qpc - start_qpc) as f64 / freq as f64);
        for t in &mut project.audio {
            t.offset = offset;
        }
    }
}

/// A seekable PCM WAV. Keep at most one page of input plus one interpolation frame.
struct WavStream {
    file: File,
    data: u64,
    frames: u64,
    rate: u32,
    stride: usize,
    page: Vec<u8>,
    first: u64,
}

impl WavStream {
    fn open(path: &Path) -> io::Result<Self> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid 16-bit PCM WAV");
        let mut file = File::open(path)?;
        let end = file.metadata()?.len();
        let mut header = [0; 12];
        file.read_exact(&mut header)?;
        if &header[..4] != b"RIFF" || &header[8..] != b"WAVE" {
            return Err(invalid());
        }
        let mut format = None;
        loop {
            let mut chunk = [0; 8];
            file.read_exact(&mut chunk)?;
            let size = u64::from(u32::from_le_bytes(chunk[4..].try_into().unwrap()));
            let body = file.stream_position()?;
            match &chunk[..4] {
                b"fmt " => {
                    if size < 16 {
                        return Err(invalid());
                    }
                    let mut fmt = [0; 16];
                    file.read_exact(&mut fmt)?;
                    let tag = u16::from_le_bytes([fmt[0], fmt[1]]);
                    let channels = u16::from_le_bytes([fmt[2], fmt[3]]);
                    let rate = u32::from_le_bytes(fmt[4..8].try_into().unwrap());
                    if !matches!(tag, 1 | 0xfffe)
                        || fmt[14..16] != [16, 0]
                        || channels == 0
                        || rate == 0
                    {
                        return Err(invalid());
                    }
                    format = Some((channels, rate));
                }
                b"data" => {
                    let (channels, rate) = format.ok_or_else(invalid)?;
                    let stride = usize::from(channels) * 2;
                    let available = end.saturating_sub(body);
                    let bytes = if size == 0 {
                        available
                    } else {
                        size.min(available)
                    };
                    return Ok(Self {
                        file,
                        data: body,
                        frames: bytes / stride as u64,
                        rate,
                        stride,
                        first: u64::MAX,
                        page: Vec::new(),
                    });
                }
                _ => {}
            }
            file.seek(SeekFrom::Start(
                body.checked_add(size + (size & 1)).ok_or_else(invalid)?,
            ))?;
        }
    }

    fn sample(&mut self, time: f64) -> io::Result<(f32, f32)> {
        let position = time * f64::from(self.rate);
        let frame = position as u64;
        if time < 0.0 || frame >= self.frames {
            return Ok((0.0, 0.0));
        }
        let next = (frame + 1).min(self.frames - 1);
        if frame < self.first || next - self.first >= (self.page.len() / self.stride) as u64 {
            let page_frames = (65536 / self.stride).max(1) as u64;
            self.first = frame / page_frames * page_frames;
            let count = (self.frames - self.first).min(page_frames + 1);
            self.page.resize(count as usize * self.stride, 0);
            self.file
                .seek(SeekFrom::Start(self.data + self.first * self.stride as u64))?;
            self.file.read_exact(&mut self.page)?;
        }
        let fraction = (position - frame as f64) as f32;
        let at = |i, ch| {
            let j = (i - self.first) as usize * self.stride + ch;
            f32::from(i16::from_le_bytes([self.page[j], self.page[j + 1]])) / 32768.0
        };
        let lerp = |ch| {
            let a = at(frame, ch);
            a + (at(next, ch) - a) * fraction
        };
        let left = lerp(0);
        Ok((left, if self.stride == 2 { left } else { lerp(2) }))
    }
}

enum Samples {
    File(WavStream),
    // Clean-up still returns its processed samples if the cache could not be written.
    Memory(Pcm),
    Failed,
}

struct Track {
    samples: Samples,
    gain: f32,
    offset: f64,
}

impl Track {
    fn open(dir: &Path, track: &AudioTrack) -> Result<Self, String> {
        let open = |path: &Path| {
            WavStream::open(path)
                .map(Samples::File)
                .map_err(|e| e.to_string())
        };
        let samples = load_audio(dir, track, open, |pcm, path| {
            Ok(path
                .and_then(|p| open(p).ok())
                .unwrap_or(Samples::Memory(pcm)))
        })?;
        Ok(Self {
            samples,
            gain: track.effective_gain(),
            offset: track.offset,
        })
    }

    fn sample(&mut self, source: f64) -> (f32, f32) {
        let t = source - self.offset;
        match &mut self.samples {
            Samples::File(wav) => match wav.sample(t) {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!("audio track read failed during export: {e}");
                    self.samples = Samples::Failed;
                    (0., 0.)
                }
            },
            Samples::Memory(pcm) => vuoom_audio::mix::sample_stereo(pcm, t),
            Samples::Failed => (0., 0.),
        }
    }
}

struct AudibleSpan {
    start: u64,
    end: u64,
    source: f64,
}

/// Audible spans use the same accumulated-time rounding and edge envelope as the PCM mixer.
pub struct Mix {
    tracks: Mutex<Vec<Track>>,
    spans: Vec<AudibleSpan>,
    frames: u64,
}

impl Mix {
    /// Load the project's audible tracks from `dir` and lay them out on the output timeline
    /// described by the export mapping (`t0`, `span`, trim-local `regions` and `cuts`).
    /// `None` when nothing audible is left (no tracks, all muted, or unreadable files).
    pub fn load(
        dir: &Path,
        project: &Project,
        t0: f64,
        span: f64,
        regions: &[SpeedRegion],
        cuts: &[Trim],
    ) -> Option<Self> {
        let tracks: Vec<_> = project
            .audio
            .iter()
            .filter(|t| t.effective_gain() > 0.0)
            .filter_map(|t| {
                Track::open(dir, t)
                    .map_err(|e| tracing::warn!("{:?} audio skipped in export: {e}", t.kind))
                    .ok()
            })
            .collect();
        if tracks.is_empty() {
            return None;
        }
        let mut spans = Vec::new();
        let mut seconds = 0.0;
        let mut frames = 0;
        for (s, e, factor) in output_segments(span, regions, cuts) {
            let (source, end) = (t0 + s, t0 + e);
            if !factor.is_finite() || factor <= 0.0 || end <= source {
                continue;
            }
            let start = frames;
            seconds += (end - source) / factor;
            frames = (seconds * f64::from(vuoom_audio::OUTPUT_RATE)).round() as u64;
            if frames > start && (factor - 1.0).abs() < 1e-6 {
                spans.push(AudibleSpan {
                    start,
                    end: frames,
                    source,
                });
            }
        }
        Some(Self {
            tracks: Mutex::new(tracks),
            spans,
            frames,
        })
    }

    pub fn frames(&self) -> u64 {
        self.frames
    }

    pub fn render(&self, start: u64, n: usize) -> Vec<i16> {
        let mut out = vec![0; 2 * n];
        let mut tracks = self.tracks.lock().unwrap_or_else(|p| p.into_inner());
        let rate = f64::from(vuoom_audio::OUTPUT_RATE);
        let fade = (vuoom_audio::mix::FADE_SECS * rate) as u64;
        let end = start.saturating_add(n as u64);
        let first = self.spans.partition_point(|sp| sp.end <= start);
        for sp in self.spans[first..].iter().take_while(|sp| sp.start < end) {
            for f in sp.start.max(start)..sp.end.min(end) {
                let source = sp.source + (f - sp.start) as f64 / rate;
                let edge = (f - sp.start).min(sp.end - 1 - f);
                let envelope = if edge < fade {
                    (edge as f32 + 0.5) / fade as f32
                } else {
                    1.0
                };
                let mut stereo = (0.0, 0.0);
                for track in tracks.iter_mut() {
                    let (l, r) = track.sample(source);
                    stereo.0 += l * track.gain;
                    stereo.1 += r * track.gain;
                }
                let i = (f - start) as usize * 2;
                out[i] = vuoom_audio::mix::to_i16(stereo.0 * envelope);
                out[i + 1] = vuoom_audio::mix::to_i16(stereo.1 * envelope);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vuoom_project::SourceInfo;

    fn project() -> Project {
        Project::new(SourceInfo {
            path: String::new(),
            width: 100,
            height: 100,
            fps: 30.0,
            duration: 4.0,
        })
    }

    #[test]
    fn recovery_rediscovers_tracks_and_shifts_them() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("mic.wav"), b"x").unwrap();
        std::fs::write(
            dir.path().join(AUDIO_META),
            r#"{"start_qpc": 1000, "freq": 1000}"#,
        )
        .unwrap();
        let mut p = project();
        // The first frame landed 50 ms after the original start.
        recover(dir.path(), &mut p, 1050);
        assert_eq!(p.audio.len(), 1);
        assert_eq!(p.audio[0].kind, AudioKind::Mic);
        assert!((p.audio[0].offset + 0.05).abs() < 1e-9);
    }

    #[test]
    fn mix_skips_muted_and_missing_tracks() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = project();
        p.audio = vec![AudioTrack::new(AudioKind::System)];
        assert!(Mix::load(dir.path(), &p, 0.0, 4.0, &[], &[]).is_none());

        let pcm = Pcm {
            rate: 8_000,
            channels: 1,
            samples: vec![1_000; 32_000],
        };
        std::fs::write(
            dir.path().join("system.wav"),
            vuoom_audio::wav::encode(&pcm),
        )
        .unwrap();
        let mix = Mix::load(dir.path(), &p, 0.0, 4.0, &[], &[]).unwrap();
        assert_eq!(mix.frames(), 4 * u64::from(vuoom_audio::OUTPUT_RATE));
        assert!(mix.render(96_000, 1)[0] > 0);

        p.audio[0].muted = true;
        assert!(Mix::load(dir.path(), &p, 0.0, 4.0, &[], &[]).is_none());
    }

    #[test]
    fn trim_and_cuts_shape_the_mix() {
        let dir = tempfile::tempdir().unwrap();
        let pcm = Pcm {
            rate: 8_000,
            channels: 1,
            samples: vec![1_000; 32_000],
        };
        std::fs::write(dir.path().join("mic.wav"), vuoom_audio::wav::encode(&pcm)).unwrap();
        let mut p = project();
        p.audio = vec![AudioTrack::new(AudioKind::Mic)];
        // Trimmed to [1, 3] with a trim-local cut at [0.5, 1.0]: 1.5 s plays.
        let cuts = [Trim {
            start: 0.5,
            end: 1.0,
        }];
        let mix = Mix::load(dir.path(), &p, 1.0, 2.0, &[], &cuts).unwrap();
        assert_eq!(mix.frames(), 72_000);
    }

    #[test]
    fn cleaned_tracks_are_made_once_and_cached() {
        let dir = tempfile::tempdir().unwrap();
        let pcm = Pcm {
            rate: 16_000,
            channels: 1,
            samples: vec![0; 16_000],
        };
        std::fs::write(dir.path().join("mic.wav"), vuoom_audio::wav::encode(&pcm)).unwrap();
        let mut t = AudioTrack::new(AudioKind::Mic);
        // No clean-up: the recording as it is.
        assert_eq!(track_pcm(dir.path(), &t).unwrap(), pcm);
        t.denoise = true;
        let cleaned = track_pcm(dir.path(), &t).unwrap();
        assert_eq!((cleaned.rate, cleaned.frames()), (48_000, 48_000));
        let cache = dir.path().join("mic.denoise.wav");
        assert!(cache.is_file());
        // A second request reads the cache (a marker sample proves it).
        let mut marked = cleaned.clone();
        marked.samples[0] = 123;
        std::fs::write(&cache, vuoom_audio::wav::encode(&marked)).unwrap();
        assert_eq!(track_pcm(dir.path(), &t).unwrap().samples[0], 123);
        // Other settings get their own copy.
        t.level = true;
        assert_eq!(track_pcm(dir.path(), &t).unwrap().samples[0], 0);
        assert!(dir.path().join("mic.denoise-level.wav").is_file());
    }

    #[test]
    fn failures_become_one_warning() {
        assert_eq!(warning(&[]), None);
        let w = warning(&["microphone unavailable".into()]).unwrap();
        assert!(w.contains("microphone unavailable"));
    }
}
