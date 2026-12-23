//! Session-side audio: starting a take's captures, turning them into project tracks,
//! carrying the WAVs through bundles and crash recovery, and mixing them for export.
//!
//! Each take stores its audio next to its frames (`mic.wav`, `system.wav`) plus a small
//! `audio.json` recording the counter-clock instant sample 0 belongs to. A track with voice
//! clean-up plays a processed copy cached beside the recording (`mic.denoise.wav`, ...).
//! See `docs/14-Audio.md` and `docs/16-Voice-Cleanup.md`.

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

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

/// Stop a take's captures. Returns the tracks that recorded something, the failures, and a
/// note for the user about tracks with a part missing.
pub fn finish(captures: Captures) -> (Vec<AudioTrack>, Vec<String>, Option<String>) {
    let mut tracks = Vec::new();
    let mut failed = Vec::new();
    let mut partial = Vec::new();
    for (kind, rec) in captures {
        let outcome = match rec.finish_with_status() {
            Ok(outcome) => outcome,
            Err(e) => {
                tracing::warn!("{kind:?} audio failed: {e}");
                failed.push(e);
                continue;
            }
        };
        if let Some(e) = &outcome.warning {
            tracing::warn!("{kind:?} audio ({} frames): {e}", outcome.frames);
        }
        if outcome.frames > 0 {
            tracks.push(AudioTrack::new(kind));
            if outcome.warning.is_some() {
                partial.push(match kind {
                    AudioKind::Mic => {
                        "The microphone stopped early, so part of its sound is missing."
                    }
                    AudioKind::System => {
                        "The computer's sound stopped early, so part of it is missing."
                    }
                });
            }
        } else if let Some(e) = outcome.warning {
            failed.push(e);
        }
    }
    let partial = (!partial.is_empty()).then(|| partial.join("\n"));
    (tracks, failed, partial)
}

/// The user-facing note for audio that couldn't be recorded, if any.
pub fn warning(failed: &[String]) -> Option<String> {
    if failed.is_empty() {
        return None;
    }
    let why: Vec<_> = failed.iter().map(|e| e.trim_end_matches('.')).collect();
    Some(format!("Audio was not recorded: {}.", why.join("; ")))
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
    if !valid_offset(t.offset) {
        return Err("This project's sound is damaged.".into());
    }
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
    let source = stamp(&raw);
    let pcm = vuoom_audio::clean::clean(&vuoom_audio::wav::read(&raw)?, t.denoise, t.level)?;
    if let Err(e) = cache_cleaned(&cached, &pcm, &raw, source) {
        tracing::warn!("{:?} clean-up not cached: {e}", t.kind);
        return cleaned(pcm, None);
    }
    cleaned(pcm, Some(&cached))
}

/// Tells one recording from another at the same path.
fn stamp(file: &Path) -> Option<(u64, SystemTime)> {
    let meta = fs::metadata(file).ok()?;
    Some((meta.len(), meta.modified().ok()?))
}

/// Keep the cleaned-up `pcm` at `cached`, beside the recording `raw` it was made from, which
/// was `source` then. That took a while: another project may have been opened in the same
/// folder since, and must not get this one's voice.
fn cache_cleaned(
    cached: &Path,
    pcm: &Pcm,
    raw: &Path,
    source: Option<(u64, SystemTime)>,
) -> Result<(), String> {
    let unchanged = || {
        let same = source.is_some() && stamp(raw) == source;
        same.then_some(()).ok_or("the clip was closed meanwhile")
    };
    unchanged()?;
    // Written aside and renamed, so a half-written copy is never mistaken for a cache.
    let part = cached.with_extension("wav.part");
    let saved = (|| {
        let mut writer = vuoom_audio::WavWriter::create(&part, pcm.rate, pcm.channels)?;
        for chunk in pcm.samples.chunks(32 * 1024) {
            writer.write(chunk)?;
        }
        writer.finish()?;
        unchanged()?;
        fs::rename(&part, cached).map_err(|e| e.to_string())
    })();
    if saved.is_err() {
        let _ = fs::remove_file(&part);
    }
    saved
}

const JOIN_ERROR: &str = "The take's sound couldn't be added. Check that there is free disk space.";
const MAX_SECONDS: f64 = 48.0 * 3600.0;

pub struct StagedAppend {
    stage: crate::frame_store::Staging,
    base: PathBuf,
    kinds: Vec<AudioKind>,
    tracks: Vec<AudioTrack>,
}

impl StagedAppend {
    pub fn commit(self) -> Result<Vec<AudioTrack>, String> {
        let _one = CLEANING.lock().unwrap_or_else(|e| e.into_inner());
        let mut installed = Vec::new();
        let result = (|| -> io::Result<()> {
            for kind in &self.kinds {
                let name = kind.file_name();
                let dst = self.base.join(name);
                let old = self.stage.0.join(format!("{name}.old"));
                if dst.try_exists()? {
                    if !dst.is_file() {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    // A second name for the original (a copy where the drive has no links):
                    // the rename below then replaces it in one step, and a crash at any point
                    // leaves one or the other.
                    if fs::hard_link(&dst, &old).is_err() {
                        fs::copy(&dst, &old)?;
                    }
                }
                installed.push((dst.clone(), old));
                fs::rename(self.stage.0.join(name), dst)?;
            }
            Ok(())
        })();
        if let Err(e) = result {
            tracing::warn!("installing joined audio failed: {e}");
            let mut restored = true;
            for (dst, old) in installed.into_iter().rev() {
                if old.is_file() {
                    restored &= fs::rename(old, dst).is_ok();
                } else if dst.exists() {
                    restored &= fs::remove_file(dst).is_ok();
                }
            }
            if !restored {
                // Keep the backups if the volume stopped accepting writes.
                self.stage.keep();
            }
            return Err(JOIN_ERROR.into());
        }
        for kind in self.kinds {
            let stem = kind.file_name().trim_end_matches(".wav");
            for tag in ["denoise", "level", "denoise-level"] {
                let _ = fs::remove_file(self.base.join(format!("{stem}.{tag}.wav")));
            }
        }
        Ok(self.tracks)
    }
}

/// Stage the WAVs beside the originals so a failed video join leaves them alone.
pub fn stage_append(
    base: &[AudioTrack],
    base_dir: &Path,
    take: &[AudioTrack],
    take_dir: &Path,
    at: f64,
) -> Result<StagedAppend, String> {
    if !(0.0..=MAX_SECONDS).contains(&at)
        || base.iter().chain(take).any(|t| !valid_offset(t.offset))
        || base.len() > 2
        || take.len() > 2
    {
        return Err(JOIN_ERROR.into());
    }
    let mut staged = StagedAppend {
        stage: crate::frame_store::Staging::new(base_dir).map_err(|_| JOIN_ERROR)?,
        base: base_dir.to_owned(),
        kinds: Vec::new(),
        tracks: base.to_vec(),
    };
    for added in take {
        let name = added.kind.file_name();
        let from = take_dir.join(name);
        let dst = staged.stage.0.join(name);
        let start = at + added.offset;
        if !valid_offset(start) || staged.kinds.contains(&added.kind) {
            return Err(JOIN_ERROR.into());
        }
        if let Some(mine) = base.iter().find(|t| t.kind == added.kind) {
            join_wav(&base_dir.join(name), &from, start - mine.offset, &dst).map_err(|e| {
                tracing::warn!("joining audio failed: {e}");
                JOIN_ERROR
            })?;
        } else {
            let stream = WavStream::open(&from).map_err(|_| JOIN_ERROR)?;
            if stream.frames == 0 || stream.frames > MAX_SECONDS as u64 * u64::from(stream.rate) {
                return Err(JOIN_ERROR.into());
            }
            fs::copy(from, dst).map_err(|_| JOIN_ERROR)?;
            staged.tracks.push(AudioTrack {
                offset: start,
                ..added.clone()
            });
        }
        staged.kinds.push(added.kind);
    }
    Ok(staged)
}

fn valid_offset(offset: f64) -> bool {
    (-MAX_SECONDS..=MAX_SECONDS).contains(&offset)
}

fn join_wav(base: &Path, take: &Path, gap: f64, dst: &Path) -> Result<(), String> {
    if !valid_offset(gap) {
        return Err(JOIN_ERROR.into());
    }
    let mut first = WavStream::open(base).map_err(|_| JOIN_ERROR)?;
    let mut next = WavStream::open(take).map_err(|_| JOIN_ERROR)?;
    let rate = first.rate;
    let channels = first.stride / 2;
    let prefix = (gap * f64::from(rate)).round() as u64;
    let frames = (next.frames as f64 * f64::from(rate) / f64::from(next.rate)).round() as u64;
    if frames == 0 {
        return Err(JOIN_ERROR.into());
    }
    if prefix.saturating_add(frames) > MAX_SECONDS as u64 * u64::from(rate) {
        return Err(JOIN_ERROR.into());
    }
    let needed = (prefix + frames) * first.stride as u64 + 44;
    if dst
        .parent()
        .and_then(crate::frame_store::free_space_bytes)
        .is_some_and(|free| free < needed)
    {
        return Err(JOIN_ERROR.into());
    }
    let mut out = vuoom_audio::WavWriter::create(dst, rate, channels as u16)?;
    let kept = prefix.min(first.frames);
    let mut block = Vec::with_capacity(32770);
    for (src, count, silence) in [(&mut first, kept, prefix - kept), (&mut next, frames, 0)] {
        if src.rate == rate && src.stride == channels * 2 {
            // Most joins just copy whole pages. Only convert a changed device format.
            let mut pos = 0;
            while pos < count {
                src.ensure_page(pos).map_err(|_| JOIN_ERROR)?;
                let start = (pos - src.first) as usize * src.stride;
                let n = (count - pos).min(((src.page.len() - start) / src.stride) as u64);
                let end = start + n as usize * src.stride;
                block.extend(
                    src.page[start..end]
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|b| i16::from_le_bytes(*b)),
                );
                out.write(&block)?;
                block.clear();
                pos += n;
            }
            out.write_silence(silence)?;
            continue;
        }
        for i in 0..count {
            let (l, r) = src
                .sample(i as f64 / f64::from(rate))
                .map_err(|_| JOIN_ERROR)?;
            let pcm = |s: f32| (s * 32768.0).round() as i16;
            if channels == 1 {
                block.push(pcm((l + r) * 0.5));
            } else {
                block.extend_from_slice(&[pcm(l), pcm(r)]);
            }
            if block.len() >= 16384 {
                out.write(&block)?;
                block.clear();
            }
        }
        out.write(&block)?;
        block.clear();
        out.write_silence(silence)?;
    }
    out.finish()?;
    Ok(())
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
        let offset = start_qpc.saturating_sub(first_frame_qpc) as f64 / freq as f64;
        // The original capture starts at zero. After an autosave that track already
        // carries the shift; later tracks keep their distance from it.
        if valid_offset(offset)
            && project.audio.iter().any(|t| t.offset == 0.0)
            && !project
                .audio
                .iter()
                .any(|t| (t.offset - offset).abs() < 1e-9)
        {
            for t in &mut project.audio {
                t.offset += offset;
            }
        }
    }
}

/// When the last of a recovered take's sound ends, in seconds from its start.
pub fn recorded_until(dir: &Path, tracks: &[AudioTrack]) -> f64 {
    tracks
        .iter()
        .filter_map(|t| {
            let wav = WavStream::open(&dir.join(t.kind.file_name())).ok()?;
            Some(t.offset + wav.frames as f64 / f64::from(wav.rate))
        })
        .fold(0.0, f64::max)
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
                        || !vuoom_audio::wav::valid_format(rate, channels)
                    {
                        return Err(invalid());
                    }
                    format = Some((channels, rate));
                }
                b"data" => {
                    let (channels, rate) = format.ok_or_else(invalid)?;
                    let stride = usize::from(channels) * 2;
                    let available = end.saturating_sub(body);
                    let bytes = vuoom_audio::wav::data_bytes(size as u32, available);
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

    fn ensure_page(&mut self, frame: u64) -> io::Result<()> {
        let next = (frame + 1).min(self.frames - 1);
        let cached_frames = (self.page.len() / self.stride) as u64;
        if frame < self.first || next.saturating_sub(self.first) >= cached_frames {
            let page_frames = (65536 / self.stride).max(1) as u64;
            self.first = frame / page_frames * page_frames;
            let count = (self.frames - self.first).min(page_frames + 1);
            self.page.resize(count as usize * self.stride, 0);
            self.file
                .seek(SeekFrom::Start(self.data + self.first * self.stride as u64))?;
            self.file.read_exact(&mut self.page)?;
        }
        Ok(())
    }

    fn sample(&mut self, time: f64) -> io::Result<(f32, f32)> {
        let position = time * f64::from(self.rate);
        let frame = position as u64;
        if time < 0.0 || frame >= self.frames {
            return Ok((0.0, 0.0));
        }
        let next = (frame + 1).min(self.frames - 1);
        self.ensure_page(frame)?;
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

    /// 1:1 bulk accumulation fast path when `self.rate == vuoom_audio::OUTPUT_RATE` and speed
    /// is 1.0: streams whole 64 KB pages in tight slice loops without per-sample `f64` math or
    /// page checks.
    fn accumulate_1to1(
        &mut self,
        t0: f64,
        count: usize,
        gain: f32,
        acc: &mut [f32],
    ) -> io::Result<()> {
        if count == 0 || self.frames == 0 {
            return Ok(());
        }
        let pos0 = t0 * f64::from(self.rate);
        if pos0.is_nan() || pos0 >= self.frames as f64 {
            return Ok(());
        }
        let skip = if pos0 < 0.0 {
            let s = (-pos0).ceil();
            if s >= count as f64 {
                return Ok(());
            }
            s as usize
        } else {
            0
        };
        let pos = (pos0 + skip as f64).max(0.0);
        let base_frame = pos.floor() as u64;
        if base_frame >= self.frames {
            return Ok(());
        }
        let frac = (pos - base_frame as f64) as f32;
        let avail = (count - skip).min((self.frames - base_frame) as usize);
        let scale = gain / 32768.0;
        let mut done = 0usize;

        while done < avail {
            let cur_frame = base_frame + done as u64;
            self.ensure_page(cur_frame)?;
            let page_frames = self.page.len() / self.stride;
            let off = (cur_frame - self.first) as usize;
            if frac == 0.0 {
                let run = (avail - done).min(page_frames - off);
                let dst = &mut acc[(skip + done) * 2..(skip + done + run) * 2];
                let src = &self.page[off * self.stride..(off + run) * self.stride];
                if self.stride == 4 {
                    for (d, s) in dst
                        .as_chunks_mut::<2>()
                        .0
                        .iter_mut()
                        .zip(src.as_chunks::<4>().0)
                    {
                        d[0] += f32::from(i16::from_le_bytes([s[0], s[1]])) * scale;
                        d[1] += f32::from(i16::from_le_bytes([s[2], s[3]])) * scale;
                    }
                } else if self.stride == 2 {
                    for (d, s) in dst
                        .as_chunks_mut::<2>()
                        .0
                        .iter_mut()
                        .zip(src.as_chunks::<2>().0)
                    {
                        let v = f32::from(i16::from_le_bytes(*s)) * scale;
                        d[0] += v;
                        d[1] += v;
                    }
                } else {
                    for (d, s) in dst
                        .as_chunks_mut::<2>()
                        .0
                        .iter_mut()
                        .zip(src.chunks_exact(self.stride))
                    {
                        d[0] += f32::from(i16::from_le_bytes([s[0], s[1]])) * scale;
                        d[1] += f32::from(i16::from_le_bytes([s[2], s[3]])) * scale;
                    }
                }
                done += run;
            } else {
                let has_next = page_frames.saturating_sub(off + 1);
                if has_next == 0 {
                    // Single final sample frame of the file (`next == cur_frame`).
                    let s = &self.page[off * self.stride..(off + 1) * self.stride];
                    let l = f32::from(i16::from_le_bytes([s[0], s[1]])) * scale;
                    let r = if self.stride == 2 {
                        l
                    } else {
                        f32::from(i16::from_le_bytes([s[2], s[3]])) * scale
                    };
                    let o = (skip + done) * 2;
                    acc[o] += l;
                    acc[o + 1] += r;
                    done += 1;
                } else {
                    let run = (avail - done).min(has_next);
                    let dst = &mut acc[(skip + done) * 2..(skip + done + run) * 2];
                    let stride = self.stride;
                    let base = off * stride;
                    if stride == 4 {
                        for (j, d) in dst.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                            let p = base + j * 4;
                            let a0 =
                                f32::from(i16::from_le_bytes([self.page[p], self.page[p + 1]]));
                            let a1 =
                                f32::from(i16::from_le_bytes([self.page[p + 2], self.page[p + 3]]));
                            let b0 =
                                f32::from(i16::from_le_bytes([self.page[p + 4], self.page[p + 5]]));
                            let b1 =
                                f32::from(i16::from_le_bytes([self.page[p + 6], self.page[p + 7]]));
                            d[0] += (a0 + (b0 - a0) * frac) * scale;
                            d[1] += (a1 + (b1 - a1) * frac) * scale;
                        }
                    } else if stride == 2 {
                        for (j, d) in dst.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                            let p = base + j * 2;
                            let a = f32::from(i16::from_le_bytes([self.page[p], self.page[p + 1]]));
                            let b =
                                f32::from(i16::from_le_bytes([self.page[p + 2], self.page[p + 3]]));
                            let v = (a + (b - a) * frac) * scale;
                            d[0] += v;
                            d[1] += v;
                        }
                    } else {
                        for (j, d) in dst.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                            let p = base + j * stride;
                            let q = p + stride;
                            let a0 =
                                f32::from(i16::from_le_bytes([self.page[p], self.page[p + 1]]));
                            let a1 =
                                f32::from(i16::from_le_bytes([self.page[p + 2], self.page[p + 3]]));
                            let b0 =
                                f32::from(i16::from_le_bytes([self.page[q], self.page[q + 1]]));
                            let b1 =
                                f32::from(i16::from_le_bytes([self.page[q + 2], self.page[q + 3]]));
                            d[0] += (a0 + (b0 - a0) * frac) * scale;
                            d[1] += (a1 + (b1 - a1) * frac) * scale;
                        }
                    }
                    done += run;
                }
            }
        }
        Ok(())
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

    fn accumulate(&mut self, src_start: f64, count: usize, out_rate: f64, acc: &mut [f32]) {
        if let Samples::File(wav) = &mut self.samples {
            if wav.rate == vuoom_audio::OUTPUT_RATE {
                if let Err(e) = wav.accumulate_1to1(src_start - self.offset, count, self.gain, acc)
                {
                    tracing::warn!("audio track read failed during export: {e}");
                    self.samples = Samples::Failed;
                }
                return;
            }
        }
        for (k, d) in acc.as_chunks_mut::<2>().0[..count].iter_mut().enumerate() {
            let (l, r) = self.sample(src_start + k as f64 / out_rate);
            d[0] += l * self.gain;
            d[1] += r * self.gain;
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
                    .or_else(|e| {
                        // The clean-up can fail where the recording itself is fine (a take of
                        // many hours): better the sound as it was than none.
                        if !t.denoise && !t.level {
                            return Err(e);
                        }
                        tracing::warn!("{:?} audio exported without clean-up: {e}", t.kind);
                        let plain = AudioTrack {
                            denoise: false,
                            level: false,
                            ..t.clone()
                        };
                        Track::open(dir, &plain)
                    })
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
        if n == 0 {
            return out;
        }
        let mut tracks = self.tracks.lock().unwrap_or_else(|p| p.into_inner());
        let rate = f64::from(vuoom_audio::OUTPUT_RATE);
        let fade = (vuoom_audio::mix::FADE_SECS * rate) as u64;
        let end = start.saturating_add(n as u64);
        let first = self.spans.partition_point(|sp| sp.end <= start);
        let mut mix_buf: Vec<f32> = Vec::new();
        for sp in self.spans[first..].iter().take_while(|sp| sp.start < end) {
            let f_lo = sp.start.max(start);
            let f_hi = sp.end.min(end);
            let count = (f_hi - f_lo) as usize;
            if count == 0 {
                continue;
            }
            mix_buf.clear();
            mix_buf.resize(count * 2, 0.0);
            let src_start = sp.source + (f_lo - sp.start) as f64 / rate;
            for track in tracks.iter_mut() {
                track.accumulate(src_start, count, rate, &mut mix_buf);
            }
            let out_base = (f_lo - start) as usize * 2;
            let dst_pairs = out[out_base..out_base + count * 2].as_chunks_mut::<2>().0;
            let src_pairs = mix_buf.as_chunks::<2>().0;
            for (k, (d, s)) in dst_pairs.iter_mut().zip(src_pairs).enumerate() {
                let f = f_lo + k as u64;
                let edge = (f - sp.start).min(sp.end - 1 - f);
                let envelope = if edge < fade {
                    (edge as f32 + 0.5) / fade as f32
                } else {
                    1.0
                };
                d[0] = vuoom_audio::mix::to_i16(s[0] * envelope);
                d[1] = vuoom_audio::mix::to_i16(s[1] * envelope);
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
    fn a_recovered_take_lasts_as_long_as_its_sound() {
        let dir = tempfile::tempdir().unwrap();
        let pcm = Pcm {
            rate: 8_000,
            channels: 1,
            samples: vec![1; 16_000],
        };
        fs::write(dir.path().join("mic.wav"), vuoom_audio::wav::encode(&pcm)).unwrap();
        let mic = AudioTrack {
            offset: 0.5,
            ..AudioTrack::new(AudioKind::Mic)
        };
        // The system track is listed but its file is gone: it adds nothing.
        let tracks = [mic, AudioTrack::new(AudioKind::System)];
        assert!((recorded_until(dir.path(), &tracks) - 2.5).abs() < 1e-9);
        assert!(recorded_until(dir.path(), &[]).abs() < 1e-9);
    }

    #[test]
    fn staged_audio_converts_rates_and_channels_and_can_be_abandoned() {
        let base = tempfile::tempdir().unwrap();
        let take = tempfile::tempdir().unwrap();
        let path = base.path().join("mic.wav");
        let pcm = Pcm {
            rate: 16000,
            channels: 1,
            samples: vec![7],
        };
        fs::write(&path, vuoom_audio::wav::encode(&pcm)).unwrap();
        let other = Pcm {
            rate: 8000,
            channels: 2,
            samples: vec![8, 12, 16, 24],
        };
        fs::write(
            take.path().join("mic.wav"),
            vuoom_audio::wav::encode(&other),
        )
        .unwrap();
        let tracks = [AudioTrack::new(AudioKind::Mic)];
        let stage = || stage_append(&tracks, base.path(), &tracks, take.path(), 2.0 / 16000.0);
        drop(stage().unwrap());
        assert_eq!(fs::read_dir(base.path()).unwrap().count(), 1);
        let staged = stage().unwrap();
        assert_eq!(vuoom_audio::wav::read(&path).unwrap(), pcm);
        assert_eq!(staged.commit().unwrap(), tracks);
        assert_eq!(
            vuoom_audio::wav::read(&path).unwrap().samples,
            [7, 0, 10, 15, 20, 20]
        );
        let mut bad = tracks.clone();
        bad[0].offset = -1e20;
        assert!(stage_append(&bad, base.path(), &tracks, take.path(), 0.0).is_err());
    }

    #[test]
    fn failed_second_install_restores_the_first_track() {
        let base = tempfile::tempdir().unwrap();
        let take = tempfile::tempdir().unwrap();
        let tracks = [
            AudioTrack::new(AudioKind::Mic),
            AudioTrack::new(AudioKind::System),
        ];
        let pcm = Pcm {
            rate: 48000,
            channels: 1,
            samples: vec![10],
        };
        for t in &tracks {
            fs::write(
                take.path().join(t.kind.file_name()),
                vuoom_audio::wav::encode(&pcm),
            )
            .unwrap();
        }
        let mic = base.path().join("mic.wav");
        fs::write(&mic, b"old").unwrap();
        let staged = stage_append(&[], base.path(), &tracks, take.path(), 1.0).unwrap();
        fs::remove_file(staged.stage.0.join("system.wav")).unwrap();
        assert!(staged.commit().is_err());
        assert_eq!(fs::read(mic).unwrap(), b"old");
    }

    #[test]
    fn saturated_stream_drops_only_the_partial_frame() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("long.wav");
        let mut wav = vuoom_audio::wav::encode(&Pcm {
            rate: 48000,
            channels: 2,
            samples: vec![0; 5],
        });
        wav[40..44].copy_from_slice(&u32::MAX.to_le_bytes());
        fs::write(&path, wav).unwrap();
        assert_eq!(WavStream::open(&path).unwrap().frames, 2);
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
    fn recovery_preserves_delayed_audio_across_autosaves() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join(AUDIO_META),
            r#"{"start_qpc":1000,"freq":1000}"#,
        )
        .unwrap();
        let mut p = project();
        p.audio.push(AudioTrack::new(AudioKind::Mic));
        p.audio.push(AudioTrack {
            offset: 30.0,
            ..AudioTrack::new(AudioKind::System)
        });
        recover(dir.path(), &mut p, 1050);
        let mut saved = Project::from_json(&p.to_json().unwrap()).unwrap();
        recover(dir.path(), &mut saved, 1050);
        assert!((saved.audio[0].offset + 0.05).abs() < 1e-9);
        assert!((saved.audio[1].offset - 29.95).abs() < 1e-9);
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
    fn a_cleaned_voice_is_not_kept_beside_another_recording() {
        let dir = tempfile::tempdir().unwrap();
        let (raw, cached) = (dir.path().join("mic.wav"), dir.path().join("cleaned.wav"));
        let pcm = Pcm {
            rate: 16_000,
            channels: 1,
            samples: vec![0; 160],
        };
        fs::write(&raw, b"one").unwrap();
        let source = stamp(&raw);
        // Another project was opened in the folder while the voice was cleaned up.
        fs::write(&raw, b"another").unwrap();
        assert!(cache_cleaned(&cached, &pcm, &raw, source).is_err());
        fs::remove_file(&raw).unwrap();
        assert!(cache_cleaned(&cached, &pcm, &raw, stamp(&raw)).is_err());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);

        fs::write(&raw, b"one").unwrap();
        cache_cleaned(&cached, &pcm, &raw, stamp(&raw)).unwrap();
        assert!(cached.is_file());
    }

    #[test]
    fn failures_become_one_warning() {
        assert_eq!(warning(&[]), None);
        let w = warning(&["microphone unavailable".into()]).unwrap();
        assert!(w.contains("microphone unavailable"));
    }

    #[test]
    fn wav_stream_48k_bulk_fast_path_matches_reference_mixer() {
        let dir = tempfile::tempdir().unwrap();
        // > 20,000 stereo frames so reads cross multiple 64 KB WAV pages.
        let frames = 24_000usize;
        let samples: Vec<i16> = (0..frames)
            .flat_map(|i| {
                let l = ((i as i32 * 13 % 20_000) - 10_000) as i16;
                let r = ((i as i32 * 29 % 20_000) - 10_000) as i16;
                [l, r]
            })
            .collect();
        let pcm = Pcm {
            rate: vuoom_audio::OUTPUT_RATE,
            channels: 2,
            samples,
        };
        std::fs::write(
            dir.path().join("system.wav"),
            vuoom_audio::wav::encode(&pcm),
        )
        .unwrap();
        for offset in [0.0, -0.000_51, 0.01] {
            let mut p = project();
            let mut tr = AudioTrack::new(AudioKind::System);
            tr.offset = offset;
            p.audio = vec![tr];
            let mix = Mix::load(dir.path(), &p, 0.0, 0.5, &[], &[]).unwrap();
            let plan = vuoom_audio::Plan::new(
                &[vuoom_audio::Segment {
                    src_start: 0.0,
                    src_end: 0.5,
                    factor: 1.0,
                }],
                vuoom_audio::OUTPUT_RATE,
            );
            let ref_track = vuoom_audio::MixTrack {
                pcm: &pcm,
                gain: 1.0,
                offset,
            };
            let got = mix.render(0, frames);
            let want = plan.render(&[ref_track], 0, frames);
            for (k, (&g, &w)) in got.iter().zip(&want).enumerate() {
                assert!(
                    (i32::from(g) - i32::from(w)).abs() <= 1,
                    "offset={offset} sample {k}: got {g}, want {w}"
                );
            }
        }
    }
}
