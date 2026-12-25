//! Disk-backed frame storage, recordings are no longer capped by RAM.
//!
//! During recording a drain thread streams every captured frame straight to
//! `%TEMP%/vuoom-recovery/<session-id>/frames.raw`, appending one fixed-size record per frame
//! to `index.bin` as it goes; the editor then reads frames back one at a time (with a
//! one-slot cache for scrubbing). Frames are stored LZ4-compressed, mostly as XOR deltas
//! against the previous frame with a keyframe every [`KEY_EVERY`] frames, which shrinks a
//! typical screencast by one to two orders of magnitude versus raw BGRA (see the codec
//! notes below). Stores written by older builds (raw BGRA) still read back unchanged.
//! Because both the bytes and their index land on disk
//! incrementally, together with a manifest written at the start of recording, a hard
//! crash mid-take is recoverable: the next launch reconstructs the frames that survived.

use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use vuoom_capture::CapturedFrame;

/// Index entry for one stored frame: QPC timestamp, dimensions, byte range and encoding.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct FrameRec {
    pub qpc: i64,
    pub w: u32,
    pub h: u32,
    pub offset: u64,
    /// Payload byte count in `frames.raw` (flags stripped).
    pub len: u32,
    /// Encoding of the payload: a combination of the `FLAG_*` bits. `0` is a raw BGRA frame,
    /// which is also what every store written before compression existed contains.
    pub flags: u8,
}

/// Payload is strip-compressed (see [`encode_frame`]) instead of raw BGRA.
pub const FLAG_COMPRESSED: u8 = 0b100;
/// Payload is the XOR of this frame against the previous frame in index order, so decoding
/// needs that frame first. Only ever set together with [`FLAG_COMPRESSED`].
pub const FLAG_DELTA: u8 = 0b010;
/// Pixels are identical to the previous frame in index order. `offset`/`len` still point at
/// the previous record's bytes so crash-trimming in [`FrameStore::open`] keeps working.
pub const FLAG_DUP: u8 = 0b001;

/// The flags ride in the top three bits of the on-disk `len` field, which is otherwise far
/// larger than any frame needs (29 bits = 512 MB, an 8K BGRA frame is ~133 MB).
const LEN_MASK: u32 = (1 << 29) - 1;

const DAMAGED: &str = "This project's recording is damaged.";
const MAX_RECORDS: usize = 8_000_000;

fn frame_bytes(w: u32, h: u32) -> Result<usize, String> {
    vuoom_encode::rgba_bytes(w, h).ok_or_else(|| DAMAGED.into())
}

fn reserve(buf: &mut Vec<u8>, len: usize) -> Result<(), String> {
    buf.try_reserve_exact(len.saturating_sub(buf.len()))
        .map_err(|_| DAMAGED.into())
}

impl FrameRec {
    /// True when this record can be decoded without first decoding its predecessor.
    fn is_anchor(&self) -> bool {
        self.flags & (FLAG_DELTA | FLAG_DUP) == 0
    }
}

/// On-disk size of one `index.bin` record: `qpc`(8) + `w`(4) + `h`(4) + `offset`(8) +
/// `len|flags`(4), little-endian. Fixed-width so a crash-torn tail is just an ignored partial
/// record and the whole index can be appended one frame at a time (no rewrite).
const REC_SIZE: usize = 28;

const CHECKPOINT: std::time::Duration = std::time::Duration::from_secs(2);

fn encode_rec(r: &FrameRec) -> [u8; REC_SIZE] {
    let mut b = [0u8; REC_SIZE];
    b[0..8].copy_from_slice(&r.qpc.to_le_bytes());
    b[8..12].copy_from_slice(&r.w.to_le_bytes());
    b[12..16].copy_from_slice(&r.h.to_le_bytes());
    b[16..24].copy_from_slice(&r.offset.to_le_bytes());
    let packed = (r.len & LEN_MASK) | (u32::from(r.flags & 0b111) << 29);
    b[24..28].copy_from_slice(&packed.to_le_bytes());
    b
}

/// Decode one `REC_SIZE`-byte record. `b` must be exactly `REC_SIZE` bytes (guaranteed by
/// the index reader), so the fixed-range slices never panic.
fn decode_rec(b: &[u8]) -> FrameRec {
    let packed = u32::from_le_bytes(b[24..28].try_into().unwrap());
    FrameRec {
        qpc: i64::from_le_bytes(b[0..8].try_into().unwrap()),
        w: u32::from_le_bytes(b[8..12].try_into().unwrap()),
        h: u32::from_le_bytes(b[12..16].try_into().unwrap()),
        offset: u64::from_le_bytes(b[16..24].try_into().unwrap()),
        len: packed & LEN_MASK,
        flags: (packed >> 29) as u8,
    }
}

// ── frame codec ──────────────────────────────────────────────────────────────────
// Raw BGRA is ~8 MB per 1080p frame, i.e. ~500 MB/s at 60 fps. Screen content is extremely
// redundant: flat UI, and between two frames usually only a caret, a hover state or a
// scrolled panel changes. So each frame is stored as LZ4 of either its pixels (a keyframe)
// or its XOR against the previous frame (a delta, mostly zero bytes, which LZ4 squeezes to
// almost nothing). The frame is cut into horizontal strips compressed in parallel, which
// keeps a 4K frame well inside a 60 fps budget; strips are also decoded in parallel.

/// Force a keyframe at least this often, bounding the delta chain a random seek replays.
pub const KEY_EVERY: u32 = 30;

/// Number of horizontal strips a new `h`-row frame is split into (1..=64). Small strips are
/// what makes a delta cheap: one that didn't change costs nothing to store or decode, so a
/// strip of a 4K frame (under 70 rows) confines a caret or a pointer to a sliver of the
/// frame. Readers take the count from the payload, so stores cut differently still open.
fn strip_count(h: u32, target_rows: u32) -> usize {
    (h / target_rows.max(1)).clamp(1, 64) as usize
}

/// Byte ranges of each of `n` strips inside a tightly packed `w`×`h` BGRA frame.
fn strip_ranges(w: u32, h: u32, n: usize) -> Vec<std::ops::Range<usize>> {
    let row = w as usize * 4;
    let h = h as usize;
    (0..n)
        .map(|k| (k * h / n) * row..((k + 1) * h / n) * row)
        .collect()
}

/// The threads that compress frames: three quarters of the processor (2 to 12 threads), so
/// a busy 4K frame fits in its 16 ms on a mid-range PC, where half the cores could not keep
/// up and frames were lost. The work per frame doesn't grow with the pool, so a small take
/// leaves these threads idle. They run below normal priority: whenever the processor is
/// contended the app being recorded and Vuoom's own panel go first, and the encoder takes
/// the idle cycles.
fn encode_pool() -> &'static rayon::ThreadPool {
    static POOL: std::sync::OnceLock<rayon::ThreadPool> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        let cores = std::thread::available_parallelism().map_or(4, usize::from);
        rayon::ThreadPoolBuilder::new()
            .num_threads((cores * 3 / 4).clamp(2, 12))
            .thread_name(|i| format!("vuoom-encode-{i}"))
            .start_handler(|_| lower_thread_priority())
            .build()
            .expect("frame encoder threads")
    })
}

/// Run the calling thread below normal priority (background work: frame encoding, the
/// live preview). Best-effort: a thread left at normal priority still works.
#[cfg(windows)]
pub fn lower_thread_priority() {
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
    };
    let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
}

/// macOS: run the calling thread at the utility quality of service (below the UI, above
/// background), the counterpart of `THREAD_PRIORITY_BELOW_NORMAL`.
#[cfg(target_os = "macos")]
pub fn lower_thread_priority() {
    // SAFETY: sets the calling thread's own QoS class.
    let _ = unsafe { libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0) };
}

/// Stub for other targets.
#[cfg(not(any(windows, target_os = "macos")))]
pub fn lower_thread_priority() {}

#[derive(Default)]
struct StripScratch {
    xor: Vec<u8>,
    compressed: Vec<u8>,
    used: usize,
}

/// Compute `dst[i] = a[i] ^ b[i]` word-wide (`u64`) and return `true` if any byte differs.
#[inline]
fn xor_diff(a: &[u8], b: &[u8], dst: &mut [u8]) -> bool {
    debug_assert_eq!(a.len(), b.len());
    debug_assert_eq!(a.len(), dst.len());
    let (ac, ar) = a.as_chunks::<8>();
    let (bc, br) = b.as_chunks::<8>();
    let (dc, dr) = dst.as_chunks_mut::<8>();
    let mut diff = 0u64;
    for ((&x, &y), d) in ac.iter().zip(bc).zip(dc) {
        let v = u64::from_ne_bytes(x) ^ u64::from_ne_bytes(y);
        *d = v.to_ne_bytes();
        diff |= v;
    }
    for ((&x, &y), d) in ar.iter().zip(br).zip(dr) {
        let v = x ^ y;
        *d = v;
        diff |= u64::from(v);
    }
    diff != 0
}

/// XOR `src` into `dst` in place using `u64` word-wide chunks.
#[inline]
fn xor_in_place(dst: &mut [u8], src: &[u8]) {
    debug_assert_eq!(dst.len(), src.len());
    let (dc, dr) = dst.as_chunks_mut::<8>();
    let (sc, sr) = src.as_chunks::<8>();
    for (d, &s) in dc.iter_mut().zip(sc) {
        let v = u64::from_ne_bytes(*d) ^ u64::from_ne_bytes(s);
        *d = v.to_ne_bytes();
    }
    for (d, &s) in dr.iter_mut().zip(sr) {
        *d ^= s;
    }
}

/// Compress `cur` (optionally as an XOR delta against `prev`, same dimensions) into the
/// strip container: `u8 n`, `n × u32 compressed len`, then the concatenated LZ4 blocks.
///
/// In a delta, strip diff, word-wide XOR, and non-zero detection are fused into one
/// parallel pass: a strip that didn't change has an empty block (`used == 0`), and if every
/// strip is unchanged the function returns `(out, true)` without serializing a container so
/// the caller can emit [`FLAG_DUP`]. `band` is the span of rows `(top, bottom)` that may
/// differ from `prev`, when the capture knows it; strips outside it aren't even compared.
fn encode_frame(
    cur: &[u8],
    prev: Option<&[u8]>,
    (w, h): (u32, u32),
    target_rows: u32,
    band: Option<(u32, u32)>,
    strips: &mut Vec<StripScratch>,
    mut out: Vec<u8>,
) -> (Vec<u8>, bool) {
    use rayon::prelude::*;
    let count = strip_count(h, target_rows);
    strips.resize_with(count, StripScratch::default);
    let row = w as usize * 4;
    encode_pool().install(|| {
        strips[..count]
            .par_iter_mut()
            .enumerate()
            .for_each(|(k, strip)| {
                let top = (k * h as usize / count) as u32;
                let bottom = ((k + 1) * h as usize / count) as u32;
                let range = top as usize * row..bottom as usize * row;
                let now = &cur[range.clone()];
                let input = if let Some(prev) = prev {
                    if band.is_some_and(|(a, b)| b <= top || a >= bottom) {
                        strip.used = 0;
                        return;
                    }
                    strip.xor.resize(now.len(), 0);
                    if !xor_diff(now, &prev[range], &mut strip.xor) {
                        strip.used = 0;
                        return;
                    }
                    strip.xor.as_slice()
                } else {
                    now
                };
                let needed = lz4_flex::block::get_maximum_output_size(input.len());
                strip.compressed.resize(needed, 0);
                strip.used = lz4_flex::block::compress_into(input, &mut strip.compressed)
                    .expect("strip output sized to LZ4 bound");
            })
    });
    let body: usize = strips[..count].iter().map(|s| s.used).sum();
    if prev.is_some() && body == 0 {
        return (out, true);
    }
    out.clear();
    out.reserve(1 + count * 4 + body);
    out.push(count as u8);
    for strip in &strips[..count] {
        out.extend_from_slice(&(strip.used as u32).to_le_bytes());
    }
    for strip in &strips[..count] {
        out.extend_from_slice(&strip.compressed[..strip.used]);
    }
    (out, false)
}

enum DecodeMode<'a> {
    Anchor,
    /// Apply a delta to the pixels already in `out`, reusing per-strip scratch space.
    InPlace(&'a mut Vec<Vec<u8>>),
    /// Decode the delta directly into `out` and XOR with a read-only cached successor.
    Reverse(&'a [u8]),
}

/// Decode a strip container into `out` (`w`×`h` BGRA).
fn decode_frame(
    payload: &[u8],
    w: u32,
    h: u32,
    out: &mut [u8],
    mode: DecodeMode<'_>,
) -> Result<(), String> {
    use rayon::prelude::*;
    let n = *payload.first().ok_or("empty frame payload")? as usize;
    if n == 0 || n > h as usize || payload.len() < 1 + n * 4 {
        return Err("corrupt frame payload".into());
    }
    let ranges = strip_ranges(w, h, n);
    let mut blocks = Vec::with_capacity(n);
    let mut at = 1 + n * 4;
    for k in 0..n {
        let len = u32::from_le_bytes(payload[1 + k * 4..5 + k * 4].try_into().unwrap()) as usize;
        let block = payload.get(at..at + len).ok_or("truncated frame payload")?;
        blocks.push(block);
        at += len;
    }
    // Split `out` into the strips' disjoint slices so they can be filled in parallel.
    let mut slices: Vec<&mut [u8]> = Vec::with_capacity(n);
    let mut rest = out;
    let mut consumed = 0;
    for r in &ranges {
        let (head, tail) = std::mem::take(&mut rest).split_at_mut(r.end - consumed);
        slices.push(head);
        rest = tail;
        consumed = r.end;
    }
    if let DecodeMode::InPlace(scratches) = mode {
        scratches.resize_with(n, Vec::new);
        slices
            .into_par_iter()
            .zip(blocks)
            .zip(scratches[..n].par_iter_mut())
            .try_for_each(|((dst, block), scratch)| -> Result<(), String> {
                if block.is_empty() {
                    return Ok(());
                }
                reserve(scratch, dst.len())?;
                scratch.resize(dst.len(), 0);
                let got = lz4_flex::block::decompress_into(block, scratch)
                    .map_err(|e| format!("frame decode: {e}"))?;
                if got != dst.len() {
                    return Err("frame decode: short delta".into());
                }
                xor_in_place(dst, &scratch[..dst.len()]);
                Ok(())
            })
    } else {
        slices.into_par_iter().zip(blocks).zip(ranges).try_for_each(
            |((dst, block), range)| -> Result<(), String> {
                // An empty delta strip is identical in both frames.
                if let DecodeMode::Reverse(next) = mode {
                    if block.is_empty() {
                        dst.copy_from_slice(&next[range]);
                        return Ok(());
                    }
                }
                let got = lz4_flex::block::decompress_into(block, dst)
                    .map_err(|e| format!("frame decode: {e}"))?;
                if got != dst.len() {
                    return Err("frame decode: short strip".into());
                }
                if let DecodeMode::Reverse(next) = mode {
                    xor_in_place(dst, &next[range]);
                }
                Ok(())
            },
        )
    }
}

// Each test gets its own recovery tree, including the real recording tests on macOS.
#[cfg(test)]
pub fn recovery_root() -> PathBuf {
    thread_local! {
        static ROOT: tempfile::TempDir = tempfile::tempdir().expect("test recovery folder");
    }
    ROOT.with(|dir| dir.path().to_owned())
}

/// Root holding the per-session recovery subdirs. Each subdir is a full frame store
/// (gigabytes), so we retain only a couple (see [`new_session_dir`]) and prune the rest.
#[cfg(not(test))]
pub fn recovery_root() -> PathBuf {
    // macOS clears `$TMPDIR` of files untouched for a few days, which would quietly eat an
    // unrecovered take; the user's Caches folder is left alone.
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join("Library/Caches/dev.vuoom.desktop/vuoom-recovery");
    }
    // The Store's copy keeps its own takes: two running side by side would prune each other's.
    let name = if cfg!(feature = "store") {
        "vuoom-store-recovery"
    } else {
        "vuoom-recovery"
    };
    std::env::temp_dir().join(name)
}

/// Free bytes available to the caller on the volume backing `path`. `None` if the query
/// fails or the volume can't be resolved, callers treat that as "unknown, don't block".
///
/// Recordings stream raw uncompressed BGRA here (~250 MB/s at 1080p, ~1 GB/s at 4K), so
/// without a guard a take can fill a system disk in minutes; this backs the record-start
/// free-space check and the drain's proactive low-space stop.
#[cfg(windows)]
pub fn free_space_bytes(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    // `GetDiskFreeSpaceExW` needs an existing directory on the target volume, but the recovery
    // root may not be created yet, walk up to the first ancestor that exists.
    let mut dir = path;
    while !dir.exists() {
        dir = dir.parent()?;
    }
    let wide: Vec<u16> = dir
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut free: u64 = 0;
    // SAFETY: `wide` is a valid NUL-terminated UTF-16 path; `free` is a live out-pointer.
    unsafe { GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&mut free), None, None) }.ok()?;
    Some(free)
}

/// Free bytes on the volume backing `path` (macOS and other Unix), via `statvfs`.
#[cfg(unix)]
pub fn free_space_bytes(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let mut dir = path;
    while !dir.exists() {
        dir = dir.parent()?;
    }
    let c = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a NUL-terminated path and `st` a live out-struct.
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    #[allow(clippy::unnecessary_cast)] // the field widths differ between platforms
    Some(st.f_bavail as u64 * st.f_frsize as u64)
}

/// Stub for other targets.
#[cfg(not(any(windows, unix)))]
pub fn free_space_bytes(_path: &Path) -> Option<u64> {
    None
}

/// The two scratch subdirs that back an opened `.vuoom` bundle. Named non-numerically so
/// recovery scanning skips them: opening a bundle must never bury the last recording's
/// recoverable session. There are two so a bundle can be copied in while the current clip
/// still reads from the other one, and a failed open leaves that clip untouched.
pub fn scratch_dirs() -> [PathBuf; 2] {
    let root = recovery_root();
    [root.join("scratch"), root.join("scratch-2")]
}

/// The scratch subdir the next open should use: whichever one `in_use` (the current clip's
/// store) isn't.
pub fn free_scratch_dir(in_use: Option<&Path>) -> PathBuf {
    let [a, b] = scratch_dirs();
    let a_in_use = in_use.is_some_and(|p| p == a);
    if a_in_use {
        b
    } else {
        a
    }
}

/// The folder of the built-in sample clip. Named non-numerically, like the scratch folders,
/// so it is no take: recovery and rotation pass it by.
pub fn sample_dir() -> PathBuf {
    recovery_root().join("sample")
}

/// Whether `dir` is one of the [`scratch_dirs`].
pub fn is_scratch(dir: &Path) -> bool {
    scratch_dirs().iter().any(|s| s == dir)
}

/// How many recorded sessions to retain: the current one plus the immediately previous, so a
/// crash at the very start of a new take can't lose the last good session. Bounds disk use,
/// these dirs each hold gigabytes of raw BGRA.
const KEEP_SESSIONS: usize = 2;

/// Parse a session subdir's file name back into its numeric id. Non-numeric entries (the
/// `scratch` dir, stray files) return `None` and are ignored by scanning/pruning, so junk in
/// the recovery root can't derail rotation.
fn session_id_of(path: &Path) -> Option<u128> {
    path.file_name()?.to_str()?.parse::<u128>().ok()
}

/// Existing session subdirs under the recovery root, newest id first. Junk (unparseable
/// names, stray files, the scratch dir) is skipped.
fn session_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<(u128, PathBuf)> = Vec::new();
    if let Ok(entries) = fs::read_dir(recovery_root()) {
        for e in entries.flatten() {
            let p = e.path();
            // A link isn't a session: pruning one would empty the folder it points at.
            if e.file_type().is_ok_and(|kind| kind.is_dir()) {
                if let Some(id) = session_id_of(&p) {
                    dirs.push((id, p));
                }
            }
        }
    }
    dirs.sort_by_key(|&(id, _)| std::cmp::Reverse(id));
    dirs.into_iter().map(|(_, p)| p).collect()
}

/// A strictly-increasing session id (ms since the epoch, bumped past the newest existing id
/// if the clock didn't advance) so "newest first" ordering is always well-defined.
fn next_session_id() -> u128 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let max_existing = session_dirs()
        .first()
        .and_then(|p| session_id_of(p))
        .unwrap_or(0);
    now.max(max_existing.saturating_add(1))
}

/// How many pruned sessions keep their manifest. A manifest is small (kilobytes to a few
/// megabytes) and holds what can't be recorded again: every pointer move, click and key
/// behind the zooms, and the edits.
const KEEP_MANIFESTS: usize = 20;

/// Marks a session whose frames were pruned and whose manifest was kept.
const PRUNED_MARKER: &str = "pruned";

/// Marks a session that was saved as a project or exported at least once.
const KEPT_MARKER: &str = "kept";

/// Whether a session dir holds any recorded frames. A take that failed to start, or was
/// stopped before its first frame, leaves a dir with nothing in it.
fn holds_frames(dir: &Path) -> bool {
    fs::metadata(raw_path(dir)).is_ok_and(|m| m.len() > 0)
}

/// Note that the take in `dir` was saved as a project or exported: pruning it later loses
/// nothing the user didn't already keep.
pub fn mark_kept(dir: &Path) {
    let _ = fs::write(dir.join(KEPT_MARKER), b"");
}

/// The take in `dir` has footage no project or export holds (again).
pub fn clear_kept(dir: &Path) {
    let _ = fs::remove_file(dir.join(KEPT_MARKER));
}

/// Marks a scratch folder whose project has edits that its own folder doesn't hold.
const EDITED_MARKER: &str = "edited";

/// The project copied into `dir` has edits that were backed up there but not saved.
pub fn mark_edited(dir: &Path) {
    let marker = dir.join(EDITED_MARKER);
    if is_scratch(dir) && !marker.exists() {
        let _ = fs::write(marker, b"");
    }
}

/// Those edits were saved, or the user let go of them.
pub fn clear_edited(dir: &Path) {
    let _ = fs::remove_file(dir.join(EDITED_MARKER));
}

/// Clear the copies the last run made of opened projects (gigabytes). One with edits that
/// were never saved, because Vuoom or the computer went down, is offered as a take to recover
/// instead. Run at startup, when none can be in use.
pub fn settle_scratch() {
    for dir in scratch_dirs() {
        // What can't be set aside is left where it is, to be tried again.
        if let Err(e) = empty_scratch(&dir) {
            tracing::error!("unsaved edits could not be set aside: {e}");
        }
    }
}

/// Empty a scratch folder that no clip reads from, after setting aside unsaved edits a crash
/// left in it. If that fails they stay, and the folder can't be used.
pub fn empty_scratch(dir: &Path) -> Result<(), String> {
    if dir.join(EDITED_MARKER).is_file() && holds_frames(dir) {
        let take = promote(dir, last_worked_on(dir))?;
        clear_edited(&take);
        // An earlier save doesn't hold these edits.
        clear_kept(&take);
    } else {
        let _ = fs::remove_dir_all(dir);
    }
    Ok(())
}

/// A session id for when the edits in `dir` were last backed up, so that they take their
/// place among the takes by age: a take that was being recorded at the crash is newer.
fn last_worked_on(dir: &Path) -> Option<u128> {
    let saved = fs::metadata(project_path(dir)).ok()?.modified().ok()?;
    let mut id = saved.duration_since(UNIX_EPOCH).ok()?.as_millis();
    while recovery_root().join(id.to_string()).exists() {
        id += 1;
    }
    Some(id)
}

/// A private sibling for writes that must leave the original intact on failure.
pub(crate) struct Staging(pub PathBuf);

impl Staging {
    pub fn keep(mut self) {
        self.0.clear();
    }

    pub fn new(parent: &Path) -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!(".vuoom-{}-{id}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

/// Replace a session's `project.json` in one step: a write cut off half way leaves the
/// earlier one.
pub fn write_manifest(dir: &Path, json: &str) -> io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    loop {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let part = dir.join(format!(".project-{}-{id}.tmp", std::process::id()));
        let mut file = match File::create_new(&part) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            result => result?,
        };
        // On the disk before the rename, or a power cut could leave an empty manifest.
        let written = file
            .write_all(json.as_bytes())
            .and_then(|()| file.sync_data());
        drop(file);
        let result = written.and_then(|()| fs::rename(&part, project_path(dir)));
        if result.is_err() {
            let _ = fs::remove_file(part);
        }
        return result;
    }
}

fn copy_folder(src: &Path, dst: &Path) -> io::Result<()> {
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let to = dst.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            fs::create_dir(&to)?;
            copy_folder(&entry.path(), &to)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), to)?;
        } else {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    Ok(())
}

/// Move a scratch or sample folder into the take rotation, where a crash can't lose it. The
/// rename needs every file in it closed; otherwise the folder is copied.
pub fn promote_to_session(dir: &Path) -> Result<PathBuf, String> {
    promote(dir, None)
}

/// [`promote_to_session`] under a session id of its own, or as the newest one.
fn promote(dir: &Path, id: Option<u128>) -> Result<PathBuf, String> {
    let root = recovery_root();
    let dst = root.join(id.unwrap_or_else(next_session_id).to_string());
    let promote = || -> io::Result<()> {
        fs::create_dir_all(&root)?;
        if dst.try_exists()? {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        if fs::rename(dir, &dst).is_err() {
            let stage = Staging::new(&root)?;
            copy_folder(dir, &stage.0)?;
            fs::rename(&stage.0, &dst)?;
            stage.keep();
            let _ = fs::remove_dir_all(dir);
        }
        Ok(())
    };
    promote().map_err(|e| {
        tracing::warn!("promoting a take failed: {e}");
        "There isn't enough disk space to add the take. Free up some space and try again."
    })?;
    Ok(dst)
}

/// Remove staging folders a crash left in the recovery root. Run at startup, when none can be
/// in use.
pub fn clear_leftovers() {
    for entry in fs::read_dir(recovery_root())
        .into_iter()
        .flatten()
        .flatten()
    {
        if entry.file_name().to_string_lossy().starts_with(".vuoom-") {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// Free a session's gigabytes but keep its manifest: everything in `dir` except
/// `project.json` is removed.
fn strip_session(dir: &Path) {
    let manifest = project_path(dir);
    if let Ok(entries) = fs::read_dir(dir) {
        for e in entries.flatten() {
            let path = e.path();
            if path == manifest {
                continue;
            }
            if e.file_type().is_ok_and(|kind| kind.is_dir()) {
                let _ = fs::remove_dir_all(&path);
            } else {
                let _ = fs::remove_file(&path);
            }
        }
    }
    let _ = fs::write(dir.join(PRUNED_MARKER), b"");
}

/// The takes the next recording prunes: all that hold frames but the newest
/// `KEEP_SESSIONS - 1`. Of those never saved or exported only the oldest goes, so a yes to the
/// one question the UI asks never costs a take it didn't mention.
fn victims(protect: Option<&Path>) -> Vec<PathBuf> {
    let kept = |d: &PathBuf| d.join(KEPT_MARKER).is_file();
    let mut dirs: Vec<_> = session_dirs()
        .into_iter()
        .filter(|d| !protect.is_some_and(|p| same_dir(d, p)) && holds_frames(d))
        .skip(KEEP_SESSIONS - 1)
        .collect();
    let oldest = dirs.iter().rposition(|d| !kept(d));
    let mut i = 0;
    dirs.retain(|d| {
        i += 1;
        kept(d) || Some(i - 1) == oldest
    });
    dirs
}

/// The earlier take the next recording would prune although it was never saved as a
/// project or exported, if there is one. The UI asks before recording over it.
pub fn take_at_risk(protect: Option<&Path>) -> Option<PathBuf> {
    victims(protect)
        .into_iter()
        .find(|d| !d.join(KEPT_MARKER).is_file())
}

/// Create a fresh session subdir under the recovery root, pruning old ones first so at most
/// [`KEEP_SESSIONS`] remain (counting the one being created). The newest existing session
/// that holds frames, the last recording's recoverable store, is always kept, so starting a
/// new take never destroys it. Returns the new dir.
pub fn new_session_dir(protect: Option<&Path>) -> PathBuf {
    let root = recovery_root();
    let _ = fs::create_dir_all(&root);
    // The victims lose their frames (the gigabytes) now but keep their manifest, up to
    // `KEEP_MANIFESTS` of them. An empty one goes entirely: a failed take must not push a real
    // one out.
    let victims = victims(protect);
    let mut manifests = 0;
    for old in session_dirs() {
        if protect.is_some_and(|p| same_dir(&old, p)) {
            continue;
        }
        let has_frames = holds_frames(&old);
        if has_frames && !victims.contains(&old) {
            continue;
        }
        if has_frames && manifests < KEEP_MANIFESTS && project_path(&old).is_file() {
            strip_session(&old);
            manifests += 1;
        } else if !has_frames && manifests < KEEP_MANIFESTS && old.join(PRUNED_MARKER).is_file() {
            manifests += 1;
        } else {
            let _ = fs::remove_dir_all(&old);
        }
    }
    let mut id = next_session_id();
    loop {
        let dir = root.join(id.to_string());
        if protect.is_some_and(|p| same_dir(&dir, p)) {
            id = id.wrapping_add(1);
            continue;
        }
        match fs::create_dir(&dir) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => id = id.wrapping_add(1),
            _ => return dir,
        }
    }
}

/// Whether two recovery dirs refer to the same session (compared by id, falling back to a
/// path match for the non-numeric scratch dir).
fn same_dir(a: &Path, b: &Path) -> bool {
    match (session_id_of(a), session_id_of(b)) {
        (Some(x), Some(y)) => x == y,
        _ => a == b,
    }
}

/// The newest session subdir that holds a non-empty, openable store and isn't `exclude` (the
/// currently-loaded session). Skips empty/torn stores, a take that crashed at the very start
/// leaves only a placeholder manifest, so recovery lands on the most recent real content.
pub fn latest_recoverable(exclude: Option<&Path>) -> Option<PathBuf> {
    for dir in session_dirs() {
        if exclude.is_some_and(|e| same_dir(e, &dir)) {
            continue;
        }
        if !project_path(&dir).exists() {
            continue;
        }
        if matches!(FrameStore::open(&dir), Ok(store) if !store.is_empty()) {
            return Some(dir);
        }
    }
    None
}

/// Recursively sum the byte size of every file under `dir`. Best-effort: an entry that can't
/// be read is skipped rather than failing the whole walk. Cheap here, the recovery root only
/// ever holds a couple of session dirs plus scratch.
pub fn dir_size(dir: &Path) -> u64 {
    let mut total = 0;
    if let Ok(entries) = fs::read_dir(dir) {
        for e in entries.flatten() {
            match e.file_type() {
                Ok(ft) if ft.is_dir() => total += dir_size(&e.path()),
                Ok(ft) if ft.is_file() => total += e.metadata().map(|m| m.len()).unwrap_or(0),
                _ => {}
            }
        }
    }
    total
}

/// Total bytes held under the recovery root and the number of stored recording sessions
/// (numeric session subdirs). Backs the storage readout in the UI. The scratch dir counts
/// toward the bytes but not the session tally.
pub fn recovery_usage() -> (u64, usize) {
    let takes = session_dirs().iter().filter(|d| holds_frames(d)).count();
    (dir_size(&recovery_root()), takes)
}

/// Delete every stored recovery dir, rotated sessions and the scratch store, except `keep`
/// (the store backing the currently-loaded clip). Returns the bytes freed. Best-effort per
/// dir: one that fails to delete is left in place and not counted.
pub fn clear_recovery(keep: Option<&Path>) -> u64 {
    let mut targets = session_dirs();
    for scratch in scratch_dirs().into_iter().chain([sample_dir()]) {
        if scratch.is_dir() {
            targets.push(scratch);
        }
    }
    let mut freed = 0;
    for dir in targets {
        if keep.is_some_and(|k| same_dir(k, &dir)) {
            continue;
        }
        let size = dir_size(&dir);
        if fs::remove_dir_all(&dir).is_ok() {
            freed += size;
        }
    }
    freed
}

fn raw_path(dir: &Path) -> PathBuf {
    dir.join("frames.raw")
}
fn index_path(dir: &Path) -> PathBuf {
    dir.join("index.bin")
}
/// Older builds wrote a single-blob JSON index; remove it so a stale one can't be paired
/// with new frames (the reader only understands the append-only binary index now).
fn legacy_index_path(dir: &Path) -> PathBuf {
    dir.join("index.json")
}

/// The project manifest saved alongside the frames (written at stop time).
pub fn project_path(dir: &Path) -> PathBuf {
    dir.join("project.json")
}

/// The previously written *distinct* frame, kept in RAM (one frame, already bounded). An
/// identical follow-up is stored as a [`FLAG_DUP`] record (no pixel I/O at all) and a
/// different one is encoded as an XOR delta against these bytes.
struct PrevFrame {
    bgra: Vec<u8>,
    w: u32,
    h: u32,
    offset: u64,
    len: u32,
}

/// Frames of compressed pixels waiting for the disk. A disk that stalls for a moment (Windows
/// flushing its cache, an antivirus scan) stalls this queue instead of the encoder, and so
/// doesn't cost frames. Bounded, so a disk that really can't keep up is felt by the capture
/// (which then skips frames) rather than filling the memory.
const DISK_QUEUE: usize = 16;

/// Maximum capacity of an encoded payload buffer recycled back from [`DiskWriter`].
/// Keeps a rare 33 MB raw fallback from sitting idle in the recycle pool forever.
const MAX_RECYCLED_PACKED: usize = 16 << 20;

/// Appends pixels and their index on its own thread, so writing never holds up encoding.
struct DiskWriter {
    completed: std::sync::mpsc::Receiver<usize>,
    /// Encoded output buffers returned by the writer thread for reuse by [`encode_frame`].
    recycle_rx: std::sync::mpsc::Receiver<Vec<u8>>,
    pending: usize,
    tx: Option<SyncSender<(Vec<u8>, FrameRec)>>,
    thread: Option<JoinHandle<Result<(), String>>>,
    /// Why writing stopped, for [`Self::write`] to report on the next frame.
    failed: Arc<Mutex<Option<String>>>,
}

impl DiskWriter {
    fn new(file: File, index: File, interval: std::time::Duration) -> Self {
        let (tx, rx) = sync_channel::<(Vec<u8>, FrameRec)>(DISK_QUEUE);
        let (done, completed) = std::sync::mpsc::channel();
        let (recycle_tx, recycle_rx) = sync_channel::<Vec<u8>>(4);
        let failed = Arc::new(Mutex::new(None));
        let note = Arc::clone(&failed);
        let thread = std::thread::spawn(move || -> Result<(), String> {
            let mut out = BufWriter::with_capacity(1 << 20, file);
            let mut idx = BufWriter::new(index);
            let mut write = || -> io::Result<()> {
                use std::sync::mpsc::RecvTimeoutError;
                use std::time::Instant;

                let mut last: Option<Instant> = None;
                let mut dirty = false;
                loop {
                    // A still screen may never send another frame to trigger a flush.
                    let item = if let Some(at) = last.filter(|_| dirty) {
                        let elapsed = Instant::now().duration_since(at);
                        match rx.recv_timeout(interval.saturating_sub(elapsed)) {
                            Ok(item) => Some(item),
                            Err(RecvTimeoutError::Timeout) => None,
                            Err(RecvTimeoutError::Disconnected) => break,
                        }
                    } else {
                        Some(match rx.recv() {
                            Ok(item) => item,
                            Err(_) => break,
                        })
                    };
                    let mut completed = None;
                    if let Some((mut bytes, rec)) = item {
                        out.write_all(&bytes)?;
                        idx.write_all(&encode_rec(&rec))?;
                        dirty = true;
                        completed = Some(bytes.len());
                        if !bytes.is_empty() && bytes.capacity() <= MAX_RECYCLED_PACKED {
                            bytes.clear();
                            let _ = recycle_tx.try_send(bytes);
                        }
                    }
                    if last.is_none_or(|at| at.elapsed() >= interval) {
                        out.flush()?;
                        idx.flush()?;
                        last = Some(Instant::now());
                        dirty = false;
                    }
                    if let Some(len) = completed {
                        let _ = done.send(len);
                    }
                }
                out.flush()?;
                idx.flush()
            };
            let result = write().map_err(|e| format!("frame write: {e}"));
            if let Err(e) = &result {
                *note.lock().unwrap_or_else(|p| p.into_inner()) = Some(e.clone());
            }
            result
        });
        Self {
            completed,
            recycle_rx,
            pending: 0,
            tx: Some(tx),
            thread: Some(thread),
            failed,
        }
    }

    /// Take a recycled encoded payload buffer if one is ready, else an empty `Vec`.
    fn take_buf(&self) -> Vec<u8> {
        self.recycle_rx.try_recv().unwrap_or_default()
    }

    /// Queue `bytes` for the disk. Fails once an earlier write has.
    fn write(&mut self, bytes: Vec<u8>, rec: FrameRec) -> Result<(), String> {
        self.pending -= self.completed.try_iter().sum::<usize>();
        while self.pending != 0 && self.pending + bytes.len() > (96 << 20) {
            self.pending -= self.completed.recv().map_err(|_| "frame writer closed")?;
        }
        self.pending += bytes.len();
        let failed = self.failed.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(e) = failed.clone() {
            return Err(e);
        }
        drop(failed);
        match &self.tx {
            Some(tx) => tx
                .send((bytes, rec))
                .map_err(|_| "frame write: writer gone".to_string()),
            None => Err("frame write: store closed".into()),
        }
    }

    /// Write out everything queued and close the file. Only the first call does anything.
    fn close(&mut self) -> Result<(), String> {
        self.tx = None;
        match self.thread.take() {
            Some(thread) => thread
                .join()
                .unwrap_or_else(|_| Err("frame write: writer panicked".into())),
            None => Ok(()),
        }
    }
}

impl Drop for DiskWriter {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

/// Append-only writer used by the recording drain thread (and bundle open). Both the pixel
/// file and the index grow incrementally, so a hard crash mid-take leaves a recoverable
/// store rather than gigabytes of un-indexed pixels.
pub struct FrameWriter {
    dir: PathBuf,
    disk: DiskWriter,
    strips: Vec<StripScratch>,
    disk_allowance: u64,
    offset: u64,
    /// Last distinct frame written, for deduplication and delta encoding (see [`push`]).
    prev: Option<PrevFrame>,
    /// Delta records written since the last anchor (keyframe / raw) record.
    since_key: u32,
    /// Running totals for the compression readout (uncompressed vs. written bytes).
    stats: StoreStats,
    /// The pixel buffer of a frame that is done with, for the capture to fill again (see
    /// [`Self::take_spare`]).
    spare: Option<Vec<u8>>,
    /// Spare encoded output buffer parked when a delta pass detected an all-zero duplicate.
    packed_spare: Option<Vec<u8>>,
}

/// Byte accounting for a store being written: what the frames would have cost raw versus
/// what actually reached disk. Logged when the store is finished.
#[derive(Debug, Clone, Copy, Default)]
struct StoreStats {
    pub frames: u64,
    pub raw_bytes: u64,
    pub stored_bytes: u64,
}

impl FrameWriter {
    /// Start a fresh store in `dir`, replacing any prior store already at that path.
    pub fn create(dir: PathBuf) -> Result<Self, String> {
        fs::create_dir_all(&dir).map_err(|e| format!("recovery dir: {e}"))?;
        // A stale manifest / index must not pair with new frames.
        let _ = fs::remove_file(project_path(&dir));
        let _ = fs::remove_file(index_path(&dir));
        let _ = fs::remove_file(legacy_index_path(&dir));
        let file = File::create(raw_path(&dir)).map_err(|e| format!("frame file: {e}"))?;
        let idx = File::create(index_path(&dir)).map_err(|e| format!("frame index: {e}"))?;
        Ok(Self {
            dir,
            disk: DiskWriter::new(file, idx, CHECKPOINT),
            strips: Vec::new(),
            disk_allowance: 0,
            offset: 0,
            prev: None,
            since_key: 0,
            stats: StoreStats::default(),
            spare: None,
            packed_spare: None,
        })
    }

    /// The pixel buffer of the frame the last [`Self::push`] finished with (the one a new
    /// frame replaced as "previous", or a duplicate's), for the capture to reuse.
    pub fn take_spare(&mut self) -> Option<Vec<u8>> {
        self.spare.take()
    }

    /// Reserve space against the encoded byte count. Include queued writes because
    /// the filesystem may not have charged those bytes to its free-space count yet.
    fn reserve_disk(&mut self, bytes: u64) -> Result<(), String> {
        if bytes > self.disk_allowance {
            let pending = self.disk.pending as u64 + (1 << 20); // disk worker's BufWriter
            let floor = (512 << 20) + pending;
            let available = free_space_bytes(&self.dir)
                .unwrap_or(u64::MAX)
                .saturating_sub(floor);
            if bytes > available {
                return Err("low on space writing frames".into());
            }
            self.disk_allowance = available.min(bytes.max(32 << 20));
        }
        self.disk_allowance -= bytes;
        Ok(())
    }

    fn emit_dup(&mut self, f: CapturedFrame) -> Result<FrameRec, String> {
        // A duplicate never touches `frames.raw`, so it cannot fail on a full disk.
        self.reserve_disk(REC_SIZE as u64)?;
        let p = self.prev.as_ref().unwrap();
        let rec = FrameRec {
            qpc: f.qpc,
            w: f.width,
            h: f.height,
            offset: p.offset,
            len: p.len,
            flags: FLAG_DUP,
        };
        self.spare = if f.bgra.is_empty() {
            None
        } else {
            Some(f.bgra)
        };
        Ok(rec)
    }

    /// Append one frame. Three shapes, cheapest first:
    /// - identical to the previous frame: a 28-byte [`FLAG_DUP`] record, no pixel I/O;
    /// - otherwise LZ4-compressed, as an XOR delta against the previous frame when the
    ///   dimensions match and the chain is shorter than [`KEY_EVERY`], else as a keyframe;
    /// - raw BGRA whenever compression would not actually save bytes (tiny or noisy frames).
    ///
    /// When the capture says which rows changed ([`CapturedFrame::dirty`]), only those are
    /// compared and compressed: the rest of the frame is known to match the previous one.
    ///
    /// Takes the frame by value so a distinct frame's buffer MOVES into the `prev` slot,
    /// cloning it would add a multi-MB memcpy per frame to the drain's hot path.
    pub fn push(&mut self, f: CapturedFrame) -> Result<(), String> {
        self.push_with_strip_height(f, 64)
    }

    /// Choose finer strips for content where only a few rows change at a time.
    pub fn push_with_strip_height(
        &mut self,
        f: CapturedFrame,
        target_rows: u32,
    ) -> Result<(), String> {
        let raw_len = frame_bytes(f.width, f.height)? as u64;
        let same_dims = self
            .prev
            .as_ref()
            .is_some_and(|p| p.w == f.width && p.h == f.height);
        let empty_dup = same_dims && f.bgra.is_empty() && f.dirty.is_some_and(|(a, b)| a >= b);
        if (!empty_dup && f.bgra.len() as u64 != raw_len) || self.stats.frames >= MAX_RECORDS as u64
        {
            return Err(DAMAGED.into());
        }
        self.stats.frames += 1;
        self.stats.raw_bytes += raw_len;
        // The rows that may differ from the previous frame (meaningless against a frame of
        // another size, and clamped: a span past the frame's end must not slice past it).
        let band = f
            .dirty
            .filter(|_| same_dims)
            .map(|(top, bottom)| (top.min(f.height), bottom.min(f.height)));
        let row = f.width as usize * 4;
        let as_delta = same_dims && self.since_key < KEY_EVERY;
        // Skip the single-threaded full-frame `is_dup` pass when `as_delta == true`:
        // `encode_frame` fuses strip diff + XOR + non-zero detection in parallel and reports
        // an all-zero frame so we emit `FLAG_DUP` directly. Keep the O(1) empty-band check
        // always, and keep the equality check on keyframe boundaries (`!as_delta`).
        let pre_dup = same_dims
            && match band {
                Some((top, bottom)) if top >= bottom => true,
                _ if as_delta => false,
                Some((top, bottom)) => self.prev.as_ref().is_some_and(|p| {
                    let rows = top as usize * row..bottom as usize * row;
                    p.bgra[rows.clone()] == f.bgra[rows]
                }),
                None => self.prev.as_ref().is_some_and(|p| p.bgra == f.bgra),
            };
        let mut payload = Vec::new();
        let rec = if pre_dup {
            self.emit_dup(f)?
        } else {
            let prev_px = if as_delta {
                self.prev.as_ref().map(|p| p.bgra.as_slice())
            } else {
                None
            };
            let dims = (f.width, f.height);
            let out_buf = self
                .packed_spare
                .take()
                .unwrap_or_else(|| self.disk.take_buf());
            let (mut packed, all_unchanged) = encode_frame(
                &f.bgra,
                prev_px,
                dims,
                target_rows,
                band,
                &mut self.strips,
                out_buf,
            );
            if all_unchanged {
                if packed.capacity() <= MAX_RECYCLED_PACKED {
                    self.packed_spare = Some(packed);
                }
                self.emit_dup(f)?
            } else {
                let (bytes, flags) = if (packed.len() as u64) < raw_len {
                    let delta = if prev_px.is_some() { FLAG_DELTA } else { 0 };
                    (packed, FLAG_COMPRESSED | delta)
                } else {
                    packed.clear();
                    packed.extend_from_slice(&f.bgra);
                    (packed, 0)
                };
                let written = bytes.len();
                self.reserve_disk(written as u64 + REC_SIZE as u64)?;
                payload = bytes;
                let rec = FrameRec {
                    qpc: f.qpc,
                    w: f.width,
                    h: f.height,
                    offset: self.offset,
                    len: written as u32,
                    flags,
                };
                self.offset += written as u64;
                self.stats.stored_bytes += written as u64;
                self.since_key = if flags & FLAG_DELTA != 0 {
                    self.since_key + 1
                } else {
                    0
                };
                // Remember this frame's pixels (its bytes live at `rec.offset`) so the next one
                // can deduplicate or delta against it. The frame it replaces is done with.
                let done = self.prev.replace(PrevFrame {
                    bgra: f.bgra,
                    w: f.width,
                    h: f.height,
                    offset: rec.offset,
                    len: rec.len,
                });
                self.spare = done.map(|p| p.bgra);
                rec
            }
        };
        self.disk.write(payload, rec)
    }

    /// Wait until every frame pushed so far is on disk, and say if one couldn't be written.
    /// Nothing more can be pushed after this.
    pub fn settle(&mut self) -> Result<(), String> {
        self.disk.close()
    }

    /// Flush both files and reopen the store for reading.
    pub fn finish(mut self) -> Result<FrameStore, String> {
        self.settle()?;
        self.log_stats();
        drop(self.disk);
        FrameStore::open(&self.dir)
    }

    /// Finalize after a mid-recording write failure (e.g. a full disk): keep the frames that
    /// were already written instead of losing the whole take. Best-effort, further I/O
    /// errors are tolerated. When the disk filled, the newest frame's tail may still be in the
    /// buffer and never reach disk; `open` drops any frame whose bytes aren't wholly on disk,
    /// so every frame the returned store exposes reads back cleanly.
    pub fn finish_salvage(mut self) -> Result<FrameStore, String> {
        tracing::warn!("finalizing a truncated recording after a mid-write failure, salvaging frames already on disk");
        // These may fail on a full disk; open()'s trim covers the gap. Log a flush failure so
        // the salvage attempt leaves a trace even when the writes themselves went silent.
        if let Err(e) = self.disk.close() {
            tracing::warn!("salvage flush of frame data failed (expected on a full disk): {e}");
        }
        drop(self.disk);
        FrameStore::open(&self.dir)
    }

    fn log_stats(&self) {
        let s = self.stats;
        if s.stored_bytes > 0 {
            tracing::info!(
                frames = s.frames,
                raw_mb = s.raw_bytes / (1024 * 1024),
                stored_mb = s.stored_bytes / (1024 * 1024),
                "frame store written ({:.1}x smaller than raw)",
                s.raw_bytes as f64 / s.stored_bytes as f64
            );
        }
    }
}

/// One frame read back from a store.
#[derive(Clone)]
pub struct StoredFrame {
    pub width: u32,
    pub height: u32,
    /// BGRA pixels, shared between frames that are identical.
    pub bgra: Arc<Vec<u8>>,
    /// Only the tests look at this: callers find frames by the index.
    #[cfg_attr(not(test), allow(dead_code))]
    pub qpc: i64,
    /// The same for two frames only when their pixels are the same, in any store of this
    /// run: lets the compositor skip uploading pixels it already has.
    pub pixels_id: u64,
}

/// Bounded LRU decode cache limits: up to 8 frames and <= 128 MB total so backward/random
/// timeline scrubbing stays snappy without replaying 30-frame delta chains.
const CACHE_MAX_FRAMES: usize = 8;
const CACHE_MAX_BYTES: usize = 128 * 1024 * 1024;

struct ReadState {
    /// Small LRU cache: recent frames stay hot for backward/random scrubbing, while
    /// sequential playback/export decodes frame `i` as a cheap delta on top of `i - 1`.
    cache: VecDeque<(u64, Arc<Vec<u8>>)>,
    /// Total BGRA bytes currently tracked across unique cached buffers.
    cache_bytes: usize,
    /// Reusable compressed-payload read buffer so sequential decoding avoids per-frame allocs.
    scratch: Vec<u8>,
    /// Persistent per-strip LZ4 delta decompression scratch buffers.
    decode_scratches: Vec<Vec<u8>>,
    /// Distinct delta records on the path back to a cached frame or anchor.
    replay: Vec<usize>,
    /// Recycled evicted pixel buffer reused when cloning a cached base or decoding an anchor.
    spare_frame: Option<Vec<u8>>,
}

impl ReadState {
    fn get(&mut self, offset: u64) -> Option<Arc<Vec<u8>>> {
        let pos = self.cache.iter().position(|(id, _)| *id == offset)?;
        let entry = self.cache.remove(pos)?;
        let pixels = Arc::clone(&entry.1);
        self.cache.push_back(entry);
        Some(pixels)
    }

    // Only called after a cache miss. Duplicate records share one offset and entry.
    fn insert(&mut self, offset: u64, pixels: Arc<Vec<u8>>) {
        self.cache_bytes += pixels.capacity();
        self.cache.push_back((offset, pixels));
        while self.cache.len() > CACHE_MAX_FRAMES
            || (self.cache.len() > 1 && self.cache_bytes > CACHE_MAX_BYTES)
        {
            let (_, evicted) = self.cache.pop_front().unwrap();
            self.cache_bytes -= evicted.capacity();
            if let Ok(buf) = Arc::try_unwrap(evicted) {
                self.spare_frame = Some(buf);
            }
        }
    }
}

#[derive(Clone, Copy, Default)]
struct SeekLink {
    anchor: u32,
    distinct: u32,
}

/// Read side of the store: random access by frame number.
pub struct FrameStore {
    index: Vec<FrameRec>,
    links: Vec<SeekLink>,
    /// Immutable file handle used for lock-free positional reads (`seek_read` / `read_exact_at`).
    file: File,
    read: Mutex<ReadState>,
    /// Tells this store's frames from those of any other opened this run.
    uid: u64,
}

/// Where the pixels end once `rec` is in the store, or `None` if the record can't be right:
/// each is a whole frame of a sane size, and leans on nothing but the one before it.
fn end_after(rec: &FrameRec, prev: Option<&FrameRec>, end: u64) -> Option<u64> {
    let bytes = frame_bytes(rec.w, rec.h).ok()?;
    let next = rec.offset.checked_add(u64::from(rec.len))?;
    // Clock readings far from the limits, so the difference of any two fits.
    if rec.len == 0 || rec.len as usize > bytes || rec.qpc.unsigned_abs() >= 1 << 62 {
        return None;
    }
    let same_size = prev.is_some_and(|p| (p.w, p.h) == (rec.w, rec.h));
    let same_range = prev.is_some_and(|p| (p.offset, p.len) == (rec.offset, rec.len));
    // Old raw stores can repeat a byte range without a duplicate flag.
    let legacy_dup = rec.flags == 0 && same_range && prev.is_some_and(|p| p.flags == 0);
    if rec.flags == FLAG_DUP || legacy_dup {
        return (same_range && same_size).then_some(end);
    }
    let whole = match rec.flags {
        0 => rec.len as usize == bytes,
        FLAG_COMPRESSED => true,
        flags => flags == (FLAG_COMPRESSED | FLAG_DELTA) && same_size,
    };
    (whole && rec.offset >= end).then_some(next)
}

impl FrameStore {
    /// Open the store in `dir` (`frames.raw` + `index.bin`).
    ///
    /// Robust against a crash mid-recording: fixed-size records mean a torn trailing record
    /// is simply ignored, and any frame whose bytes didn't fully reach
    /// `frames.raw` is dropped, so the store only exposes frames that read back cleanly.
    pub fn open(dir: &Path) -> Result<Self, String> {
        static NEXT_UID: AtomicU64 = AtomicU64::new(1);
        let idx = File::open(index_path(dir)).map_err(|e| format!("frame index: {e}"))?;
        let count = idx.metadata().map_err(|e| e.to_string())?.len() / REC_SIZE as u64;
        if count > MAX_RECORDS as u64 {
            return Err(DAMAGED.into());
        }
        let mut reader = io::BufReader::new(idx);
        let file = File::open(raw_path(dir)).map_err(|e| format!("frame file: {e}"))?;
        let raw_len = file.metadata().map_err(|e| e.to_string())?.len();
        let mut index: Vec<FrameRec> = Vec::new();
        let mut links = Vec::new();
        let mut link = SeekLink::default();
        let mut end = 0;
        let mut chunk = [0; REC_SIZE];
        for _ in 0..count {
            reader.read_exact(&mut chunk).map_err(|_| DAMAGED)?;
            let rec = decode_rec(&chunk);
            // The first record that can't be right ends what can be played, whether its pixels
            // never reached the disk or a power cut left zeros in its place. All before it
            // still plays: one bad byte must not cost the user the whole take.
            match end_after(&rec, index.last(), end) {
                Some(next) if next <= raw_len => end = next,
                _ => break,
            }
            if rec.is_anchor() {
                link.anchor = index.len() as u32;
            }
            if rec.flags != FLAG_DUP {
                link.distinct = index.len() as u32;
            }
            links.try_reserve(1).map_err(|_| DAMAGED)?;
            links.push(link);
            index.try_reserve(1).map_err(|_| DAMAGED)?;
            index.push(rec);
        }
        Ok(Self {
            index,
            links,
            file,
            read: Mutex::new(ReadState {
                cache: VecDeque::with_capacity(CACHE_MAX_FRAMES),
                cache_bytes: 0,
                scratch: Vec::new(),
                decode_scratches: Vec::new(),
                replay: Vec::with_capacity(KEY_EVERY as usize),
                spare_frame: None,
            }),
            uid: NEXT_UID.fetch_add(1, Ordering::Relaxed),
        })
    }

    pub fn len(&self) -> usize {
        self.index.len()
    }

    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    /// The per-frame metadata (for time lookups without touching the disk).
    pub fn recs(&self) -> &[FrameRec] {
        &self.index
    }

    /// Content identifier shared only by records backed by identical pixels (`None` if out of
    /// bounds). Lock-free and zero-decode so exporters can skip duplicate frames upfront.
    pub fn pixels_id_at(&self, i: usize) -> Option<u64> {
        self.index.get(i).map(|rec| (self.uid << 44) ^ rec.offset)
    }

    /// Frame `i`'s record as a frame with the pixels `bgra`.
    fn stored(&self, i: usize, bgra: Arc<Vec<u8>>) -> StoredFrame {
        let rec = self.index[i];
        StoredFrame {
            width: rec.w,
            height: rec.h,
            bgra,
            qpc: rec.qpc,
            // A duplicate shares its original's offset, and every other record has its own.
            pixels_id: (self.uid << 44) ^ rec.offset,
        }
    }

    /// Load frame `i` (cached for repeat hits).
    ///
    /// Anchor records (raw / keyframe) decode on their own. A cached successor can undo
    /// its delta in one step. Otherwise replay forward from the nearest anchor or cached
    /// predecessor. [`KEY_EVERY`] bounds that replay, and
    /// sequential access (playback, export) costs exactly one delta per frame, or nothing at
    /// all for a duplicate.
    pub fn frame(&self, i: usize) -> Result<StoredFrame, String> {
        self.decode(i, &|| false, true)?
            .ok_or_else(|| "frame decode cancelled".into())
    }

    /// Load frame `i`, aborting early with `Ok(None)` if `is_stale()` becomes true between
    /// delta replay steps (e.g., when rapid timeline scrubbing supersedes an older seek).
    pub fn frame_cancellable(
        &self,
        i: usize,
        is_stale: &dyn Fn() -> bool,
    ) -> Result<Option<StoredFrame>, String> {
        self.decode(i, is_stale, false)
    }

    fn decode(
        &self,
        i: usize,
        is_stale: &dyn Fn() -> bool,
        sequential: bool,
    ) -> Result<Option<StoredFrame>, String> {
        self.index.get(i).ok_or("no such frame")?;
        if is_stale() {
            return Ok(None);
        }
        let mut rs_guard = self.read.lock().unwrap_or_else(|e| e.into_inner());
        let rs = &mut *rs_guard;
        if let Some(pixels) = rs.get(self.index[i].offset) {
            return Ok(Some(self.stored(i, pixels)));
        }
        if is_stale() {
            return Ok(None);
        }
        // The next delta is (next XOR current), so XORing it with next restores current.
        // If that later payload is unreadable, the earlier frame can still play normally.
        if let Some((k, next)) = self.cached_successor(i, rs) {
            let spare = rs.spare_frame.take();
            let result = self.decode_direct(k, &mut rs.scratch, spare, Some(&next));
            // Let insertion recycle even a successor too large to keep beside this frame.
            drop(next);
            if let Ok(buf) = result {
                if is_stale() {
                    rs.spare_frame = Some(buf);
                    return Ok(None);
                }
                let frame = self.stored(i, Arc::new(buf));
                rs.insert(self.index[i].offset, Arc::clone(&frame.bgra));
                return Ok(Some(frame));
            }
        }
        // Walk back to the nearest anchor or cached frame (whichever is closer).
        let mut start = self.links[i].distinct as usize;
        let mut cached_pos = None;
        rs.replay.clear();
        while !self.index[start].is_anchor() {
            rs.replay.try_reserve(1).map_err(|_| DAMAGED)?;
            rs.replay.push(start);
            start = self.links[start - 1].distinct as usize;
            if let Some(pos) = rs
                .cache
                .iter()
                .position(|(id, _)| *id == self.index[start].offset)
            {
                cached_pos = Some(pos);
                break;
            }
        }
        let spare = rs.spare_frame.take();
        let mut buf = match cached_pos {
            // Only consume a sequential predecessor if no preview or queued frame owns it.
            Some(pos)
                if sequential
                    && rs.replay.len() == 1
                    && Arc::strong_count(&rs.cache[pos].1) == 1 =>
            {
                let (_, pixels) = rs.cache.remove(pos).unwrap();
                rs.cache_bytes -= pixels.capacity();
                rs.spare_frame = spare;
                Arc::unwrap_or_clone(pixels)
            }
            Some(pos) => {
                let mut dst = spare.unwrap_or_default();
                dst.clear();
                reserve(&mut dst, rs.cache[pos].1.len())?;
                dst.extend_from_slice(&rs.cache[pos].1);
                dst
            }
            None => self.decode_direct(start, &mut rs.scratch, spare, None)?,
        };
        for &k in rs.replay.iter().rev() {
            let rec = self.index[k];
            if is_stale() {
                rs.spare_frame = Some(buf);
                return Ok(None);
            }
            if buf.len() != rec.w as usize * rec.h as usize * 4 {
                rs.spare_frame = Some(buf);
                return Err("frame delta dimension mismatch".into());
            }
            read_payload_at(&self.file, &rec, &mut rs.scratch)?;
            decode_frame(
                &rs.scratch,
                rec.w,
                rec.h,
                &mut buf,
                DecodeMode::InPlace(&mut rs.decode_scratches),
            )?;
        }
        let frame = self.stored(i, Arc::new(buf));
        rs.insert(self.index[i].offset, Arc::clone(&frame.bgra));
        Ok(Some(frame))
    }

    fn cached_successor(&self, i: usize, rs: &mut ReadState) -> Option<(usize, Arc<Vec<u8>>)> {
        // Decode anchors directly, even when a later frame is cached.
        if self.links[i].distinct == self.links[i].anchor {
            return None;
        }
        let mut next = i + 1;
        // Offsets never decrease. Skip even a long static stretch without scanning it.
        if self.index.get(next)?.flags == FLAG_DUP {
            next += self.index[next..].partition_point(|r| r.offset == self.index[i].offset);
        }
        let delta = self.index.get(next)?;
        if delta.flags & FLAG_DELTA == 0 {
            return None;
        }
        Some((next, rs.get(delta.offset)?))
    }

    /// The index of the nearest anchor (keyframe) at or before `i`, without decoding pixels.
    pub fn anchor_index_near(&self, i: usize) -> Option<usize> {
        self.links.get(i).map(|link| link.anchor as usize)
    }

    /// The nearest frame at or before `i` that decodes on its own: as good as frame `i` for
    /// a thumbnail, and a fraction of the work. Completely lock-free (uses positional file
    /// reads and leaves the LRU cache untouched) so background thumbnails never contend with
    /// foreground scrubbing.
    pub fn keyframe_near(&self, i: usize) -> Result<StoredFrame, String> {
        let k = self
            .anchor_index_near(i)
            .ok_or("frame store has no keyframe")?;
        let mut payload = Vec::new();
        let bgra = self.decode_direct(k, &mut payload, None, None)?;
        Ok(self.stored(k, Arc::new(bgra)))
    }

    /// Decode one anchor, or undo one delta given its decoded pixels. Positional I/O
    /// keeps thumbnail reads lock-free. Reuse `spare` to avoid a multi-MB allocation.
    fn decode_direct(
        &self,
        k: usize,
        payload: &mut Vec<u8>,
        spare: Option<Vec<u8>>,
        successor: Option<&[u8]>,
    ) -> Result<Vec<u8>, String> {
        let rec = self.index[k];
        let expected = frame_bytes(rec.w, rec.h)?;
        if rec.flags & FLAG_COMPRESSED == 0 {
            let mut out = spare.unwrap_or_default();
            read_payload_at(&self.file, &rec, &mut out)?;
            if out.len() != expected {
                return Err(format!(
                    "raw frame length {} does not match {}x{}x4",
                    out.len(),
                    rec.w,
                    rec.h
                ));
            }
            return Ok(out);
        }
        read_payload_at(&self.file, &rec, payload)?;
        let mut out = spare.unwrap_or_default();
        reserve(&mut out, expected)?;
        out.resize(expected, 0);
        if successor.is_some_and(|next| next.len() != expected) {
            return Err("frame delta dimension mismatch".into());
        }
        let mode = successor.map_or(DecodeMode::Anchor, DecodeMode::Reverse);
        decode_frame(payload, rec.w, rec.h, &mut out, mode)?;
        Ok(out)
    }
}

/// Positional exact read that never mutates a shared file cursor (lock-free across threads).
#[cfg(windows)]
fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_read(buf, offset) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "failed to fill whole buffer",
                ));
            }
            Ok(n) => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Positional exact read via `pread` on Unix/macOS (lock-free across threads).
#[cfg(unix)]
fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, offset)
}

/// Fallback positional read for targets without `FileExt`.
#[cfg(not(any(windows, unix)))]
fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = file.try_clone()?;
    f.seek(SeekFrom::Start(offset))?;
    f.read_exact(buf)
}

/// Read one record's payload bytes into `buf` (resized to fit) via positional I/O.
fn read_payload_at(file: &File, rec: &FrameRec, buf: &mut Vec<u8>) -> Result<(), String> {
    reserve(buf, rec.len as usize)?;
    buf.resize(rec.len as usize, 0);
    read_exact_at(file, buf, rec.offset).map_err(|e| format!("frame read: {e}"))
}

/// Copy the store in `src` into `dst` (which is created), rewriting every timestamp through
/// `map_qpc`. The pixel file is copied byte-for-byte, so saving or opening a project costs
/// one file copy instead of re-encoding every frame.
pub fn copy_store(src: &Path, dst: &Path, map_qpc: impl Fn(i64) -> i64) -> Result<usize, String> {
    let store = FrameStore::open(src)?;
    fs::create_dir_all(dst).map_err(|e| format!("store dir: {e}"))?;
    let _ = fs::remove_file(legacy_index_path(dst));
    fs::copy(raw_path(src), raw_path(dst)).map_err(|e| format!("copy frames: {e}"))?;
    let mut idx = Vec::new();
    reserve(&mut idx, store.len() * REC_SIZE)?;
    for r in store.recs() {
        idx.extend_from_slice(&encode_rec(&FrameRec {
            qpc: map_qpc(r.qpc),
            ..*r
        }));
    }
    fs::write(index_path(dst), idx).map_err(|e| format!("write index: {e}"))?;
    Ok(store.len())
}

/// Add the store in `take` to the end of the store in `base`, with `shift` added to each of
/// its timestamps, and reopen it. Frames of `base` past that point are left over from an
/// earlier take that was never added completely: they go. The frames are copied as they are; the first of a take is
/// always a keyframe, so nothing in it depends on what now comes before it. The pixels land
/// first so the index never points into an unfinished copy.
pub fn append_store(base: &Path, take: &Path, shift: i64) -> Result<FrameStore, String> {
    let original = FrameStore::open(base)?;
    let added = FrameStore::open(take)?;
    let end = |recs: &[FrameRec]| {
        let last = recs.last().ok_or(DAMAGED)?;
        last.offset.checked_add(u64::from(last.len)).ok_or(DAMAGED)
    };
    let first = added.recs().first().ok_or(DAMAGED)?.qpc;
    let first = first.checked_add(shift).ok_or(DAMAGED)?;
    let own = original.recs().partition_point(|r| r.qpc <= first);
    let at = end(&original.recs()[..own])?;
    let bytes = end(added.recs())?;
    let count = own.checked_add(added.len()).ok_or(DAMAGED)?;
    if count > MAX_RECORDS || at.checked_add(bytes).is_none() {
        return Err(DAMAGED.into());
    }
    let idx_len = (own * REC_SIZE) as u64;
    drop(original);
    let stage = Staging::new(base).map_err(|e| format!("frame index: {e}"))?;
    let open = |path| File::options().read(true).write(true).open(path);
    let mut raw = open(raw_path(base)).map_err(|e| format!("frame file: {e}"))?;
    let mut idx = open(index_path(base)).map_err(|e| format!("frame index: {e}"))?;
    // Save only what is cut off. They must not become readable when the new pixels arrive.
    let save_tail = |file: &mut File, start, name: &str| -> io::Result<File> {
        file.seek(SeekFrom::Start(start))?;
        let mut tail = File::create_new(stage.0.join(name))?;
        io::copy(file, &mut tail)?;
        file.seek(SeekFrom::Start(start))?;
        Ok(tail)
    };
    let mut raw_tail = save_tail(&mut raw, at, "pixels").map_err(|e| e.to_string())?;
    let mut idx_tail = save_tail(&mut idx, idx_len, "records").map_err(|e| e.to_string())?;
    let result = (|| -> Result<FrameStore, String> {
        idx.set_len(idx_len).map_err(|e| e.to_string())?;
        raw.set_len(at).map_err(|e| e.to_string())?;
        let mut src = File::open(raw_path(take))
            .map_err(|e| e.to_string())?
            .take(bytes);
        if io::copy(&mut src, &mut raw).map_err(|e| e.to_string())? != bytes {
            return Err(DAMAGED.into());
        }
        raw.flush().map_err(|e| e.to_string())?;
        let mut out = BufWriter::new(&mut idx);
        for r in added.recs() {
            out.write_all(&encode_rec(&FrameRec {
                qpc: r.qpc.checked_add(shift).ok_or(DAMAGED)?,
                offset: r.offset.checked_add(at).ok_or(DAMAGED)?,
                ..*r
            }))
            .map_err(|e| e.to_string())?;
        }
        out.flush().map_err(|e| e.to_string())?;
        drop(out);
        let joined = FrameStore::open(base)?;
        if joined.len() != count {
            return Err(DAMAGED.into());
        }
        Ok(joined)
    })();
    if result.is_err() {
        // On a full disk release both appends before restoring either old tail.
        let pixels = raw.set_len(at);
        let records = idx.set_len(idx_len);
        let restore = |file: &mut File, start, tail: &mut File| -> io::Result<()> {
            file.seek(SeekFrom::Start(start))?;
            tail.rewind()?;
            io::copy(tail, file)?;
            file.flush()
        };
        let a = pixels.and_then(|()| restore(&mut raw, at, &mut raw_tail));
        let b = records.and_then(|()| restore(&mut idx, idx_len, &mut idx_tail));
        if let Err(e) = a.and(b) {
            tracing::error!("restoring frame tails failed: {e}");
            stage.keep();
        }
    }
    result
}

/// How many frame records `dir`'s index holds, readable or not. More than
/// [`FrameStore::len`] means the store was cut short (its tail is dropped on open).
pub fn record_count(dir: &Path) -> usize {
    let len = fs::metadata(index_path(dir)).map_or(0, |m| m.len());
    usize::try_from(len).unwrap_or(0) / REC_SIZE
}

/// Whether `dir` holds a frame store (used to tell new project bundles from PNG ones).
pub fn has_store(dir: &Path) -> bool {
    raw_path(dir).is_file() && index_path(dir).is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh, unique temp dir for one test's store (auto-cleaned at the end of the test).
    fn tmp_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("vuoom-fs-test-{tag}-{n}-{seq}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A 2x2 BGRA frame whose 16 bytes are all `fill`.
    fn frame(fill: u8, qpc: i64) -> CapturedFrame {
        CapturedFrame {
            width: 2,
            height: 2,
            bgra: vec![fill; 2 * 2 * 4],
            qpc,
            dirty: None,
        }
    }

    fn assert_pixels(store: &FrameStore, i: usize, fill: u8, qpc: i64) {
        let f = store.frame(i).unwrap();
        assert_eq!(f.width, 2);
        assert_eq!(f.height, 2);
        assert_eq!(f.qpc, qpc);
        assert_eq!(*f.bgra, vec![fill; 16], "frame {i} pixels");
    }

    #[test]
    fn rotation_protects_the_base_and_reports_only_unkept_victims() {
        let root = recovery_root();
        let base = root.join("1");
        let other = root.join("2");
        let recent = root.join("3");
        for dir in [&base, &other, &recent] {
            fs::create_dir(dir).unwrap();
            fs::write(raw_path(dir), b"x").unwrap();
            write_manifest(dir, "old").unwrap();
            write_manifest(dir, "new").unwrap();
        }
        mark_kept(&other);
        assert_eq!(take_at_risk(Some(&base)), None);
        clear_kept(&other);
        assert_eq!(take_at_risk(Some(&base)).as_ref(), Some(&other));
        new_session_dir(Some(&base));
        assert!(holds_frames(&base) && holds_frames(&recent));
        assert!(!holds_frames(&other));
        assert_eq!(fs::read(project_path(&other)).unwrap(), b"new");
        assert_ne!(std::thread::spawn(recovery_root).join().unwrap(), root);
    }

    #[test]
    fn a_recording_costs_at_most_the_one_take_it_asked_about() {
        let root = recovery_root();
        for id in 1..=4 {
            let dir = root.join(id.to_string());
            fs::create_dir(&dir).unwrap();
            fs::write(raw_path(&dir), b"x").unwrap();
            write_manifest(&dir, "take").unwrap();
        }
        let holds = |id: u32| holds_frames(&root.join(id.to_string()));
        // 1 and 2 were never kept, 3 was: the next recording may take 3 and the oldest.
        mark_kept(&root.join("3"));
        assert_eq!(take_at_risk(None), Some(root.join("1")));
        new_session_dir(None);
        assert_eq!([1, 2, 3, 4].map(holds), [false, true, false, true]);
        assert_eq!(take_at_risk(None), Some(root.join("2")));
    }

    #[test]
    fn unsaved_edits_of_an_opened_project_outlive_a_crash() {
        let [first, second] = scratch_dirs();
        for dir in [&first, &second] {
            fs::create_dir_all(dir).unwrap();
            fs::write(raw_path(dir), b"pixels").unwrap();
            mark_kept(dir);
        }
        // Only the second was edited after it was opened.
        mark_edited(&second);
        settle_scratch();
        assert!(!first.exists() && !second.exists());
        let takes = session_dirs();
        assert_eq!(takes.len(), 1);
        assert_eq!(fs::read(raw_path(&takes[0])).unwrap(), b"pixels");
        assert!(!takes[0].join(EDITED_MARKER).exists());
        assert!(!takes[0].join(KEPT_MARKER).exists(), "not saved anywhere");

        // Saved, or let go of: nothing to bring back.
        fs::create_dir_all(&first).unwrap();
        fs::write(raw_path(&first), b"pixels").unwrap();
        mark_edited(&first);
        clear_edited(&first);
        settle_scratch();
        assert!(!first.exists());
        assert_eq!(session_dirs().len(), 1);
    }

    #[test]
    fn a_take_cut_off_by_a_crash_is_offered_before_older_edits() {
        let [scratch, _] = scratch_dirs();
        fs::create_dir_all(&scratch).unwrap();
        fs::write(raw_path(&scratch), b"project").unwrap();
        write_manifest(&scratch, "edits").unwrap();
        mark_edited(&scratch);
        // Recorded a minute after the edits were backed up, and one from long before.
        let minute = next_session_id() + 60_000;
        for (id, frames) in [(1, "old"), (minute, "take")] {
            let dir = recovery_root().join(id.to_string());
            fs::create_dir_all(&dir).unwrap();
            fs::write(raw_path(&dir), frames).unwrap();
        }
        settle_scratch();
        let newest_first: Vec<_> = session_dirs()
            .iter()
            .map(|dir| fs::read_to_string(raw_path(dir)).unwrap())
            .collect();
        assert_eq!(newest_first, ["take", "project", "old"]);
    }

    #[test]
    fn promotion_preserves_files_without_rotating_sessions() {
        let src = sample_dir();
        fs::create_dir(&src).unwrap();
        fs::write(raw_path(&src), b"pixels").unwrap();
        let dir = promote_to_session(&src).unwrap();
        assert!(session_id_of(&dir).is_some());
        assert_eq!(fs::read(raw_path(&dir)).unwrap(), b"pixels");
        assert!(!src.exists());
        assert!(promote_to_session(&src).is_err());
        assert_eq!(session_dirs(), [dir]);
    }

    #[test]
    fn writer_checkpoints_first_frame_and_quiet_tail() {
        let dir = tempfile::tempdir().unwrap();
        let mut disk = DiskWriter::new(
            File::create(raw_path(dir.path())).unwrap(),
            File::create(index_path(dir.path())).unwrap(),
            std::time::Duration::from_millis(10),
        );
        for i in 0..2 {
            let rec = FrameRec {
                w: 1,
                h: 1,
                qpc: i,
                offset: i as u64 * 4,
                len: 4,
                flags: 0,
            };
            disk.write(vec![i as u8; 4], rec).unwrap();
            disk.pending -= disk.completed.recv().unwrap();
            if i == 0 {
                assert_eq!(FrameStore::open(dir.path()).unwrap().len(), 1);
            }
        }
        let start = std::time::Instant::now();
        while record_count(dir.path()) < 2 {
            assert!(start.elapsed() < CHECKPOINT);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(FrameStore::open(dir.path()).unwrap().len(), 2);
    }

    #[test]
    fn dedup_stores_identical_frame_as_backreference() {
        let dir = tmp_dir("dedup");
        let mut w = FrameWriter::create(dir.clone()).unwrap();
        w.push(frame(0xAA, 10)).unwrap(); // A
        w.push(frame(0xAA, 20)).unwrap(); // A again (duplicate)
        w.push(frame(0xBB, 30)).unwrap(); // B
        let store = w.finish().unwrap();

        // Only A's and B's pixels hit frames.raw, the duplicate wrote no pixels.
        let raw_len = fs::metadata(raw_path(&dir)).unwrap().len();
        assert_eq!(raw_len, 32, "raw file holds A(16)+B(16), not the duplicate");

        // All three records still read back the correct pixels & timestamps.
        assert_eq!(store.len(), 3);
        assert_pixels(&store, 0, 0xAA, 10);
        assert_pixels(&store, 1, 0xAA, 20);
        assert_pixels(&store, 2, 0xBB, 30);

        // The duplicate record back-references A's byte range.
        let recs = store.recs();
        assert_eq!(recs[1].offset, recs[0].offset);
        assert_eq!(recs[1].len, recs[0].len);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dimension_change_is_not_deduplicated() {
        let dir = tmp_dir("dims");
        let mut w = FrameWriter::create(dir.clone()).unwrap();
        // Two frames with the same fill byte but different sizes must both be stored raw.
        w.push(CapturedFrame {
            width: 2,
            height: 2,
            bgra: vec![0xAA; 16],
            qpc: 1,
            dirty: None,
        })
        .unwrap();
        w.push(CapturedFrame {
            width: 3,
            height: 2,
            bgra: vec![0xAA; 24],
            qpc: 2,
            dirty: None,
        })
        .unwrap();
        let store = w.finish().unwrap();

        // Both frames wrote their own pixels: the second is neither a duplicate nor a delta
        // against a frame of another size.
        let recs = store.recs();
        assert_eq!(store.len(), 2);
        assert_ne!(recs[1].offset, recs[0].offset);
        assert_eq!(recs[1].flags & (FLAG_DUP | FLAG_DELTA), 0);
        let f = store.frame(1).unwrap();
        assert_eq!((f.width, (*f.bgra).clone()), (3, vec![0xAA; 24]));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_keeps_all_when_last_record_is_a_backreferencing_dup() {
        // A, B, B: the final record is a duplicate pointing back at B's on-disk bytes.
        let dir = tmp_dir("trim-dup-tail");
        let mut w = FrameWriter::create(dir.clone()).unwrap();
        w.push(frame(0xAA, 1)).unwrap();
        w.push(frame(0xBB, 2)).unwrap();
        w.push(frame(0xBB, 3)).unwrap(); // dup of B
        w.finish().unwrap();

        // Re-open from disk: the trailing dup's target bytes exist, so all three survive.
        let store = FrameStore::open(&dir).unwrap();
        assert_eq!(store.len(), 3);
        assert_pixels(&store, 2, 0xBB, 3);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_record_that_cant_be_right_ends_the_store_but_not_the_take() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(raw_path(dir.path()), [0; 32]).unwrap();
        let a = FrameRec {
            qpc: 1,
            w: 2,
            h: 2,
            offset: 0,
            len: 16,
            flags: 0,
        };
        let b = FrameRec { offset: 16, ..a };
        let path = index_path(dir.path());
        for bad in [
            FrameRec {
                offset: u64::MAX,
                ..b
            },
            FrameRec {
                flags: FLAG_DELTA,
                ..b
            },
            FrameRec {
                flags: FLAG_DUP | FLAG_COMPRESSED,
                ..a
            },
            FrameRec {
                flags: FLAG_DUP,
                w: 1,
                ..a
            },
            FrameRec {
                flags: FLAG_DUP,
                ..b
            },
            FrameRec {
                flags: FLAG_DELTA | FLAG_COMPRESSED,
                w: 4,
                ..b
            },
            FrameRec {
                flags: FLAG_COMPRESSED,
                w: 100_000,
                h: 100_000,
                ..b
            },
            FrameRec { qpc: i64::MIN, ..b },
            // What a power cut leaves behind.
            FrameRec {
                qpc: 0,
                w: 0,
                h: 0,
                offset: 0,
                len: 0,
                flags: 0,
            },
            FrameRec { len: 15, ..b },
            FrameRec { offset: 8, ..b },
            FrameRec { offset: 40, ..b },
        ] {
            fs::write(&path, [encode_rec(&a), encode_rec(&bad)].concat()).unwrap();
            let store = FrameStore::open(dir.path()).unwrap();
            assert_eq!(store.len(), 1, "{bad:?}");
            assert!(store.frame(0).is_ok());
        }
        fs::write(&path, [encode_rec(&a), encode_rec(&a)].concat()).unwrap();
        assert_eq!(FrameStore::open(dir.path()).unwrap().len(), 2);
        assert!(frame_bytes(8192, 4320).is_ok());
    }

    #[test]
    fn push_checks_pixels_but_accepts_empty_repeats() {
        let dir = tempfile::tempdir().unwrap();
        let mut w = FrameWriter::create(dir.path().to_owned()).unwrap();
        let mut short = frame(1, 1);
        short.bgra.pop();
        assert!(w.push(short).is_err());
        let empty = || CapturedFrame {
            bgra: vec![],
            dirty: Some((0, 0)),
            ..frame(1, 2)
        };
        assert!(w.push(empty()).is_err());
        w.push(frame(1, 1)).unwrap();
        w.push(empty()).unwrap();
        assert_pixels(&w.finish().unwrap(), 1, 1, 2);
    }

    #[test]
    fn open_truncates_at_a_forward_record_past_eof() {
        // A, A(dup), B on disk, then simulate a crash that lost B's pixel bytes by truncating
        // frames.raw to just A's 16 bytes. B's forward record now overruns EOF and is dropped,
        // but the two A records (offset 0, within EOF) survive.
        let dir = tmp_dir("trim-forward");
        let mut w = FrameWriter::create(dir.clone()).unwrap();
        w.push(frame(0xAA, 1)).unwrap();
        w.push(frame(0xAA, 2)).unwrap(); // dup
        w.push(frame(0xBB, 3)).unwrap();
        w.finish().unwrap();

        // Chop frames.raw back to A's bytes only.
        let f = File::options().write(true).open(raw_path(&dir)).unwrap();
        f.set_len(16).unwrap();
        drop(f);

        let store = FrameStore::open(&dir).unwrap();
        assert_eq!(
            store.len(),
            2,
            "B's forward record is trimmed; both A's remain"
        );
        assert_pixels(&store, 0, 0xAA, 1);
        assert_pixels(&store, 1, 0xAA, 2);

        let _ = fs::remove_dir_all(&dir);
    }

    /// A `w`×`h` frame of mostly flat "UI" with a moving 8×8 block (screen-like, compressible).
    fn screen(w: u32, h: u32, step: u32, qpc: i64) -> CapturedFrame {
        let mut bgra = vec![0x30u8; (w * h * 4) as usize];
        let bx = (step * 5) % (w - 8);
        let by = (step * 3) % (h - 8);
        for y in by..by + 8 {
            for x in bx..bx + 8 {
                let i = ((y * w + x) * 4) as usize;
                bgra[i..i + 4].copy_from_slice(&[step as u8, 0x80, 0xF0, 0xFF]);
            }
        }
        CapturedFrame {
            width: w,
            height: h,
            bgra,
            qpc,
            dirty: None,
        }
    }

    /// `screen`, saying which rows changed since the step before it: the rows of the box
    /// then and the box now.
    fn screen_with_rows(w: u32, h: u32, step: u32, qpc: i64) -> CapturedFrame {
        let rows = |s: u32| ((s * 3) % (h - 8), (s * 3) % (h - 8) + 8);
        let (was, now) = (rows(step.saturating_sub(1)), rows(step));
        CapturedFrame {
            dirty: Some((was.0.min(now.0), was.1.max(now.1))),
            ..screen(w, h, step, qpc)
        }
    }

    #[test]
    fn frames_that_say_which_rows_changed_store_the_same_pixels() {
        // Tall enough for several strips, so most of each delta is unchanged strips.
        let (w, h, n) = (64u32, 480u32, 70u32);
        let dir = tmp_dir("band");
        let mut writer = FrameWriter::create(dir.clone()).unwrap();
        // The first frame can't say (None); the rest name their rows. Frame 20 repeats 19
        // with an empty span, frame 40 repeats 39 with a span that changed nothing.
        let step_of = |i: u32| match i {
            20 => 19,
            40 => 39,
            _ => i,
        };
        for i in 0..n {
            let mut f = screen_with_rows(w, h, step_of(i), i64::from(i));
            f.dirty = match i {
                0 => None,
                20 => Some((0, 0)),
                40 => Some((100, 140)),
                // A span running past the frame is clamped, not trusted.
                50 => f.dirty.map(|(top, _)| (top, h + 500)),
                _ => f.dirty,
            };
            // After a repeat, the next frame's rows are relative to the repeated frame.
            if i == 21 || i == 41 {
                f.dirty = Some((0, h));
            }
            writer.push(f).unwrap();
            // Every frame after the first hands a buffer back for reuse.
            assert_eq!(writer.take_spare().is_some(), i > 0, "frame {i}");
        }
        let store = writer.finish().unwrap();
        assert_eq!(store.len(), n as usize);
        assert_ne!(store.recs()[20].flags & FLAG_DUP, 0);
        assert_ne!(store.recs()[40].flags & FLAG_DUP, 0);
        // Forwards, then backwards (every seek replays a delta chain).
        let order = (0..n).chain((0..n).rev());
        for i in order {
            let got = store.frame(i as usize).unwrap();
            let want = screen(w, h, step_of(i), 0);
            assert!(*got.bgra == want.bgra, "frame {i} differs");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unchanged_strips_cost_almost_nothing() {
        // The same frames, stored with and without their changed rows named: the pixels
        // are the same (the test above), and neither store may come out bigger.
        let (w, h, n) = (64u32, 960u32, 20u32);
        let size = |named: bool| {
            let dir = tmp_dir(if named { "band-on" } else { "band-off" });
            let mut writer = FrameWriter::create(dir.clone()).unwrap();
            for i in 0..n {
                let mut f = screen_with_rows(w, h, i, i64::from(i));
                if !named || i == 0 {
                    f.dirty = None;
                }
                writer.push(f).unwrap();
            }
            drop(writer.finish().unwrap());
            let bytes = fs::metadata(raw_path(&dir)).unwrap().len();
            let _ = fs::remove_dir_all(&dir);
            bytes
        };
        assert_eq!(size(true), size(false));
    }

    #[test]
    fn compressed_deltas_round_trip_in_any_access_order() {
        let dir = tmp_dir("codec");
        let (w, h) = (320, 200);
        let n = KEY_EVERY as usize * 2 + 7;
        let mut w_ = FrameWriter::create(dir.clone()).unwrap();
        for i in 0..n {
            // Every 4th frame repeats its predecessor to exercise FLAG_DUP inside chains.
            let step = if i % 4 == 3 { i as u32 - 1 } else { i as u32 };
            w_.push(screen(w, h, step, i as i64)).unwrap();
        }
        let stats = w_.stats;
        let store = w_.finish().unwrap();
        assert_eq!(store.len(), n);
        assert!(
            stats.stored_bytes * 20 < stats.raw_bytes,
            "screen-like frames should compress >20x, got {stats:?}"
        );
        let flags: Vec<u8> = store.recs().iter().map(|r| r.flags).collect();
        assert_eq!(flags[0], FLAG_COMPRESSED, "first frame is a keyframe");
        assert!(flags.contains(&(FLAG_COMPRESSED | FLAG_DELTA)));
        assert!(flags.contains(&FLAG_DUP));

        // Sequential, reverse and scattered reads all reproduce the exact pixels.
        let expect = |i: usize| {
            let step = if i % 4 == 3 { i as u32 - 1 } else { i as u32 };
            screen(w, h, step, i as i64).bgra
        };
        let reopened = FrameStore::open(&dir).unwrap();
        for s in [&store, &reopened] {
            for i in (0..n).chain((0..n).rev()).chain([40, 3, 61, 0, 33, 32, 31]) {
                let f = s.frame(i).unwrap();
                assert_eq!(f.qpc, i as i64);
                assert!(*f.bgra == expect(i), "frame {i} pixels");
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn keyframes_bound_the_delta_chain() {
        let dir = tmp_dir("keys");
        let mut w_ = FrameWriter::create(dir.clone()).unwrap();
        for i in 0..100 {
            w_.push(screen(256, 192, i, i64::from(i))).unwrap();
        }
        let store = w_.finish().unwrap();
        let mut chain = 0;
        for r in store.recs() {
            if r.flags & FLAG_DELTA != 0 {
                chain += 1;
                assert!(chain <= KEY_EVERY, "delta chain exceeded KEY_EVERY");
            } else {
                chain = 0;
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn crash_torn_compressed_tail_is_trimmed() {
        let dir = tmp_dir("torn");
        let mut w_ = FrameWriter::create(dir.clone()).unwrap();
        for i in 0..10 {
            w_.push(screen(256, 192, i, i64::from(i))).unwrap();
        }
        let store = w_.finish().unwrap();
        let last = *store.recs().last().unwrap();
        drop(store);
        // Lose the final frame's bytes, as a crash between index flush and data flush would.
        let f = File::options().write(true).open(raw_path(&dir)).unwrap();
        f.set_len(last.offset + u64::from(last.len) - 1).unwrap();
        drop(f);
        let store = FrameStore::open(&dir).unwrap();
        assert_eq!(store.len(), 9);
        assert!(*store.frame(8).unwrap().bgra == screen(256, 192, 8, 8).bgra);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn copy_store_rebases_timestamps_and_keeps_pixels() {
        let src = tmp_dir("copy-src");
        let dst = tmp_dir("copy-dst");
        let mut w_ = FrameWriter::create(src.clone()).unwrap();
        for i in 0..12 {
            w_.push(screen(256, 192, i, 1000 + i64::from(i))).unwrap();
        }
        w_.finish().unwrap();
        assert_eq!(copy_store(&src, &dst, |q| q - 1000).unwrap(), 12);
        assert!(has_store(&dst));
        let store = FrameStore::open(&dst).unwrap();
        for i in 0..12 {
            let f = store.frame(i).unwrap();
            assert_eq!(f.qpc, i as i64);
            assert!(*f.bgra == screen(256, 192, i as u32, 0).bgra);
        }
        let _ = fs::remove_dir_all(&src);
        let _ = fs::remove_dir_all(&dst);
    }

    #[test]
    fn append_restores_torn_tails_on_error_and_discards_them_on_success() {
        let base = tempfile::tempdir().unwrap();
        let take = tempfile::tempdir().unwrap();
        let mut w = FrameWriter::create(base.path().to_owned()).unwrap();
        w.push(frame(1, 1)).unwrap();
        w.push(frame(2, 2)).unwrap();
        w.finish().unwrap();
        let raw = raw_path(base.path());
        let idx = index_path(base.path());
        File::options()
            .write(true)
            .open(&raw)
            .unwrap()
            .set_len(19)
            .unwrap();
        File::options()
            .append(true)
            .open(&idx)
            .unwrap()
            .write_all(b"tail")
            .unwrap();
        let before = (fs::read(&raw).unwrap(), fs::read(&idx).unwrap());
        let mut w = FrameWriter::create(take.path().to_owned()).unwrap();
        w.push(frame(3, 1)).unwrap();
        w.finish().unwrap();
        assert!(append_store(base.path(), take.path(), i64::MAX).is_err());
        assert_eq!((fs::read(raw).unwrap(), fs::read(idx).unwrap()), before);
        let joined = append_store(base.path(), take.path(), 2).unwrap();
        assert_eq!(joined.len(), 2);
        assert_pixels(&joined, 1, 3, 3);
    }

    #[test]
    fn a_take_appended_to_a_store_reads_back_after_it() {
        let (first, second) = (tmp_dir("base"), tmp_dir("take"));
        let mut w = FrameWriter::create(first.clone()).unwrap();
        for i in 0..40 {
            w.push(screen(256, 192, i, i64::from(i))).unwrap();
        }
        drop(w.finish().unwrap());
        let mut w = FrameWriter::create(second.clone()).unwrap();
        for i in 0..40 {
            w.push(screen(256, 192, i + 100, i64::from(i))).unwrap();
        }
        drop(w.finish().unwrap());
        let store = append_store(&first, &second, 1000).unwrap();
        assert_eq!(store.len(), 80);
        // The first take is untouched, the second follows it, in any order of reading.
        assert!(*store.frame(79).unwrap().bgra == screen(256, 192, 139, 0).bgra);
        assert!(*store.frame(5).unwrap().bgra == screen(256, 192, 5, 0).bgra);
        let joined = store.frame(40).unwrap();
        assert!(*joined.bgra == screen(256, 192, 100, 0).bgra);
        assert_eq!(joined.qpc, 1000);
        let _ = fs::remove_dir_all(&first);
        let _ = fs::remove_dir_all(&second);
    }

    #[test]
    fn sequential_decode_skips_duplicates_and_reuses_only_unshared_pixels() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = FrameWriter::create(dir.path().to_owned()).unwrap();
        for i in 0..100 {
            writer.push(screen(128, 128, 0, i)).unwrap();
        }
        writer.push(screen(128, 128, 1, 100)).unwrap();
        writer.push(screen(128, 128, 2, 101)).unwrap();
        let store = writer.finish().unwrap();
        assert_eq!(store.anchor_index_near(101), Some(0));
        assert_eq!(store.links[99].distinct, 0);
        let first = store.frame(99).unwrap();
        let ptr = first.bgra.as_ptr();
        drop(first);
        let held = store.frame(100).unwrap();
        assert_eq!(held.bgra.as_ptr(), ptr);
        let next = store.frame(101).unwrap();
        assert_ne!(held.bgra.as_ptr(), next.bgra.as_ptr());
        assert_eq!(*held.bgra, screen(128, 128, 1, 0).bgra);
        assert_eq!(*next.bgra, screen(128, 128, 2, 0).bgra);
        assert_eq!(*store.frame(99).unwrap().bgra, screen(128, 128, 0, 0).bgra);
    }

    #[test]
    fn reverse_step_skips_duplicates_and_retries_after_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = FrameWriter::create(dir.path().to_owned()).unwrap();
        let target = KEY_EVERY - 1;
        for step in 0..=target {
            writer
                .push(screen(128, 256, step, i64::from(step)))
                .unwrap();
        }
        for time in 100..200 {
            writer.push(screen(128, 256, target, time)).unwrap();
        }
        writer.push(screen(128, 256, KEY_EVERY, 200)).unwrap();
        writer.push(screen(128, 256, KEY_EVERY + 1, 201)).unwrap();
        let store = writer.finish().unwrap();
        let key = store.len() - 1;
        assert_eq!(store.anchor_index_near(key), Some(key));
        let anchor = store.frame(key).unwrap();
        let next = store.frame(key - 1).unwrap();
        assert!(*next.bgra == screen(128, 256, KEY_EVERY, 200).bgra);

        let i = target as usize;
        let calls = std::cell::Cell::new(0);
        let stale = || {
            calls.set(calls.get() + 1);
            calls.get() >= 3
        };
        assert!(store.frame_cancellable(i, &stale).unwrap().is_none());
        assert!(store
            .read
            .lock()
            .unwrap()
            .get(store.index[i].offset)
            .is_none());

        // Allow one delta after the two initial checks, never a full chain replay.
        calls.set(0);
        let prior = store
            .frame_cancellable(i, &|| {
                calls.set(calls.get() + 1);
                calls.get() > 3
            })
            .unwrap()
            .unwrap();
        let dup = store.frame(key - 2).unwrap();
        assert_eq!((prior.qpc, dup.qpc), (i64::from(target), 199));
        assert!(Arc::ptr_eq(&prior.bgra, &dup.bgra));
        assert_eq!(prior.pixels_id, dup.pixels_id);
        assert!(*prior.bgra == screen(128, 256, target, 0).bgra);
        assert!(*next.bgra == screen(128, 256, KEY_EVERY, 200).bgra);
        assert!(*anchor.bgra == screen(128, 256, KEY_EVERY + 1, 201).bgra);
    }

    #[test]
    fn corrupt_successor_does_not_cost_a_readable_predecessor() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = FrameWriter::create(dir.path().to_owned()).unwrap();
        for step in 0..=5 {
            writer
                .push(screen(128, 256, step, i64::from(step)))
                .unwrap();
        }
        let store = writer.finish().unwrap();
        let held = store.frame(5).unwrap();
        // Damage the next delta after it was cached. Undoing it must fall back to replay.
        let mut raw = File::options()
            .write(true)
            .open(raw_path(dir.path()))
            .unwrap();
        raw.seek(SeekFrom::Start(store.index[5].offset)).unwrap();
        raw.write_all(&[0]).unwrap();
        let prior = store.frame_cancellable(4, &|| false).unwrap().unwrap();
        assert_eq!(prior.qpc, 4);
        assert!(*prior.bgra == screen(128, 256, 4, 4).bgra);
        assert!(*held.bgra == screen(128, 256, 5, 5).bgra);
        let reopened = FrameStore::open(dir.path()).unwrap();
        assert!(reopened.frame(5).is_err());
        assert!(*reopened.frame(4).unwrap().bgra == *prior.bgra);
    }

    #[test]
    fn a_duplicate_shares_its_originals_pixels() {
        let dir = tmp_dir("share");
        let mut w = FrameWriter::create(dir.clone()).unwrap();
        w.push(frame(0xAA, 10)).unwrap();
        w.push(frame(0xAA, 20)).unwrap();
        w.push(frame(0xBB, 30)).unwrap();
        let store = w.finish().unwrap();
        let (a, b, c) = (
            store.frame(0).unwrap(),
            store.frame(1).unwrap(),
            store.frame(2).unwrap(),
        );
        assert!(Arc::ptr_eq(&a.bgra, &b.bgra), "no copy for a duplicate");
        assert_eq!((a.qpc, b.qpc), (10, 20), "each keeps its own time");
        assert_eq!(a.pixels_id, b.pixels_id);
        assert_ne!(b.pixels_id, c.pixels_id);
        // Another store's frames are never mistaken for these.
        let other = FrameStore::open(&dir).unwrap();
        assert_ne!(other.frame(0).unwrap().pixels_id, a.pixels_id);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stores_cut_into_other_strip_counts_still_open() {
        // What older builds wrote: 16 strips where this one cuts more.
        let (w, h) = (64u32, 2160u32);
        let px = vec![7u8; (w * h * 4) as usize];
        let n = 16;
        let mut payload = vec![n as u8];
        let blocks: Vec<Vec<u8>> = strip_ranges(w, h, n)
            .into_iter()
            .map(|r| lz4_flex::block::compress(&px[r]))
            .collect();
        for b in &blocks {
            payload.extend_from_slice(&(b.len() as u32).to_le_bytes());
        }
        for b in &blocks {
            payload.extend_from_slice(b);
        }
        let mut out = vec![0u8; px.len()];
        decode_frame(&payload, w, h, &mut out, DecodeMode::Anchor).unwrap();
        assert!(out == px);
    }

    #[test]
    fn corrupt_strip_counts_are_refused() {
        let mut out = vec![0u8; 16];
        assert!(decode_frame(&[0], 2, 2, &mut out, DecodeMode::Anchor).is_err());
        assert!(decode_frame(&[200], 2, 2, &mut out, DecodeMode::Anchor).is_err());
    }

    #[test]
    fn a_thumbnail_comes_from_the_keyframe_before_it() {
        let dir = tmp_dir("keyframe");
        let mut w = FrameWriter::create(dir.clone()).unwrap();
        for i in 0..KEY_EVERY as i64 + 10 {
            w.push(screen(256, 192, i as u32, i)).unwrap();
        }
        let store = w.finish().unwrap();
        // Frame 5 is a delta: the frame handed back is the first, and whole.
        let key = store.keyframe_near(5).unwrap();
        assert_eq!(key.qpc, 0);
        assert!(*key.bgra == screen(256, 192, 0, 0).bgra);
        assert!(store.keyframe_near(9999).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    /// A 4K desktop: flat panels and rows of small dark marks where text would be.
    fn desktop(w: usize, h: usize) -> Vec<u8> {
        let mut px = vec![0u8; w * h * 4];
        for (y, row) in px.chunks_exact_mut(w * 4).enumerate() {
            let panel = 236 - ((y / 240) % 3) as u8 * 18;
            for (x, p) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let line = y % 26 < 15 && x > 120 && x % 3840 < 3000;
                let ink = line && (x * 7 + (y / 26) * 31) % 11 < 4;
                let v = if ink { 40 } else { panel };
                *p = [v, v, v, 255];
            }
        }
        px
    }

    /// Paint noise over a rectangle, as a video playing on screen would.
    fn noise(px: &mut [u8], w: usize, (x0, y0, rw, rh): (usize, usize, usize, usize), seed: u64) {
        let mut s = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        for y in y0..y0 + rh {
            let row = &mut px[(y * w + x0) * 4..(y * w + x0 + rw) * 4];
            for p in row.as_chunks_mut::<4>().0 {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                p[..3].copy_from_slice(&s.to_le_bytes()[..3]);
            }
        }
    }

    /// Writes `count` 4K frames through the store and reads them back, printing the rates.
    fn bench(
        name: &str,
        count: usize,
        mut next: impl FnMut(usize, &mut Vec<u8>) -> Option<(u32, u32)>,
    ) {
        use std::time::Instant;
        let (w, h) = (3840usize, 2160usize);
        let dir = tmp_dir("perf");
        let mut writer = FrameWriter::create(dir.clone()).unwrap();
        let mut px = desktop(w, h);
        let mut took = std::time::Duration::ZERO;
        for i in 0..count {
            let dirty = next(i, &mut px);
            let frame = CapturedFrame {
                width: w as u32,
                height: h as u32,
                bgra: px.clone(),
                qpc: i as i64,
                dirty,
            };
            let start = Instant::now();
            writer.push(frame).unwrap();
            took += start.elapsed();
        }
        let start = Instant::now();
        let store = writer.finish().unwrap();
        let settled = start.elapsed();
        let written = count as f64 / (took + settled).as_secs_f64();
        let start = Instant::now();
        for i in 0..store.len() {
            store.frame(i).unwrap();
        }
        let read = store.len() as f64 / start.elapsed().as_secs_f64();
        let start = Instant::now();
        let seeks = 24;
        for k in 0..seeks {
            store.frame((k * 37 + 11) % store.len()).unwrap();
        }
        let seek = start.elapsed().as_secs_f64() * 1000.0 / seeks as f64;
        let size = fs::metadata(raw_path(&dir)).map_or(0, |m| m.len());
        println!(
            "PERF store 4K {name}: write {written:.0} fps, read {read:.0} fps, \
             seek {seek:.0} ms, {:.1} MB/frame",
            size as f64 / count as f64 / 1e6
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "a 4K benchmark, run by the engine-4k workflow"]
    fn perf_4k_frame_store() {
        // Typing: a word's worth of pixels, and the capture says which rows.
        bench("typing", 120, |i, px| {
            let y = 300 + i % 40;
            noise(px, 3840, (400 + i * 12, y, 12, 24), i as u64);
            Some((y as u32, y as u32 + 24))
        });
        // The same through Windows Graphics Capture, which doesn't say.
        bench("typing, no rows", 120, |i, px| {
            noise(px, 3840, (400 + i * 12, 300, 12, 24), i as u64);
            None
        });
        // Scrolling: every row of the screen changes.
        bench("scrolling", 90, |_, px| {
            px.rotate_left(3840 * 4 * 6);
            None
        });
        // The worst case: a 1080p video in the middle of the screen.
        bench("video", 90, |i, px| {
            noise(px, 3840, (960, 540, 1920, 1080), i as u64);
            None
        });
    }

    #[test]
    fn record_flags_round_trip_through_the_index_encoding() {
        let r = FrameRec {
            qpc: -5,
            w: 7680,
            h: 4320,
            offset: 1 << 40,
            len: 7680 * 4320 * 4,
            flags: FLAG_COMPRESSED | FLAG_DELTA,
        };
        let d = decode_rec(&encode_rec(&r));
        assert_eq!(
            (d.qpc, d.w, d.h, d.offset, d.len, d.flags),
            (r.qpc, r.w, r.h, r.offset, r.len, r.flags)
        );
    }

    #[test]
    fn frame_cancellable_aborts_when_stale_and_recycles_buffer() {
        let dir = tmp_dir("cancellable");
        let mut w = FrameWriter::create(dir.clone()).unwrap();
        for i in 0..12 {
            w.push(screen(128, 128, i, i64::from(i))).unwrap();
        }
        let store = w.finish().unwrap();
        let calls = std::cell::Cell::new(0usize);
        let cancelled = store
            .frame_cancellable(10, &|| {
                let n = calls.get() + 1;
                calls.set(n);
                // Cancel midway through delta replay (after pre-lock + cache checks + a few deltas).
                n >= 5
            })
            .unwrap();
        assert!(cancelled.is_none());
        // The store's cache and recycled spare buffer remain healthy for subsequent reads.
        let got = store.frame_cancellable(10, &|| false).unwrap().unwrap();
        assert!(*got.bgra == screen(128, 128, 10, 10).bgra);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn keyframe_near_is_lock_free_while_read_mutex_is_held() {
        let dir = tmp_dir("lockfree-kf");
        let mut w = FrameWriter::create(dir.clone()).unwrap();
        for i in 0..8 {
            w.push(screen(128, 128, i, i64::from(i))).unwrap();
        }
        let store = w.finish().unwrap();
        let _held = store.read.lock().unwrap();
        let key = store.keyframe_near(5).unwrap();
        assert_eq!(key.qpc, 0);
        assert!(*key.bgra == screen(128, 128, 0, 0).bgra);
        drop(_held);
        let _ = fs::remove_dir_all(&dir);
    }
}
