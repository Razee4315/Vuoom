//! MP4 (H.264) export via Windows Media Foundation's sink writer.
//!
//! No bundled ffmpeg: the OS H.264 encoder MFT does the work. Frames go to it as NV12, the
//! format every H.264 encoder takes natively, converted from the compositor's RGBA here
//! ([`rgba_to_nv12`]) with the BT.709 studio-range matrix, and both ends of the encoder are
//! tagged BT.709 to match. Handing the sink writer RGB instead would leave the conversion to
//! a converter it inserts on its own, whose matrix follows the frame size (BT.601 for small
//! frames) and isn't written into the file: players then guess, and colors shift.
//!
//! The encoder is asked for the High profile and average-bitrate VBR (flat stretches of a
//! screen recording cost almost nothing, and a zoom gets the bits they saved) with a
//! keyframe every two seconds. The sink writer only considers hardware encoders (NVENC,
//! Quick Sync, AMF) when the hardware-transforms attribute is set, so it is, with fallbacks
//! to Microsoft's software encoder and then to the encoder's own defaults for a driver that
//! rejects the setup. Sink-writer throttling stays on: it blocks a write while too many frames
//! wait for the encoder, which is all that keeps a 4K export from queueing frames in memory
//! faster than a software encoder takes them, until the computer runs out.
//! With a soundtrack, an AAC stream (48 kHz stereo, 192 kbps, the OS encoder again) is fed
//! 16-bit PCM interleaved with the video; if the AAC encoder is unavailable the file is
//! written without audio rather than failing.
//! Compile-verified on CI; the encode path needs a real Windows session to run.

/// BT.709 luma weights for studio range (16..=235), in 15-bit fixed point.
const Y_R: i32 = 5983;
const Y_G: i32 = 20127;
const Y_B: i32 = 2032;
/// BT.709 chroma weights for studio range (16..=240), in 15-bit fixed point.
const CB_R: i32 = -3298;
const CB_G: i32 = -11094;
const CB_B: i32 = 14392;
const CR_R: i32 = 14392;
const CR_G: i32 = -13073;
const CR_B: i32 = -1319;

fn luma(r: u8, g: u8, b: u8) -> u8 {
    let y = Y_R * i32::from(r) + Y_G * i32::from(g) + Y_B * i32::from(b);
    (((y + (1 << 14)) >> 15) + 16) as u8
}

/// One chroma sample from the SUMS of a 2x2 block's channels (hence the two extra bits).
fn chroma(wr: i32, wg: i32, wb: i32, (r, g, b): (i32, i32, i32)) -> u8 {
    (((wr * r + wg * g + wb * b + (1 << 16)) >> 17) + 128) as u8
}

/// Two rows of tightly-packed 4-byte pixels (`BGRA = false` for RGBA, `BGRA = true` for
/// BGRA) into two rows of luma and one row of interleaved chroma (2×2 box average).
#[inline]
fn nv12_row_pair_scalar<const BGRA: bool>(
    src: &[u8],
    w: usize,
    y_rows: &mut [u8],
    uv_row: &mut [u8],
) {
    let (top, bottom) = src.split_at(w * 4);
    let (y_top, y_bottom) = y_rows.split_at_mut(w);
    let (top, _) = top.as_chunks::<8>();
    let (bottom, _) = bottom.as_chunks::<8>();
    let (y_top, _) = y_top.as_chunks_mut::<2>();
    let (y_bottom, _) = y_bottom.as_chunks_mut::<2>();
    let (uv, _) = uv_row.as_chunks_mut::<2>();
    let lumas = y_top.iter_mut().zip(y_bottom);
    let blocks = top.iter().zip(bottom).zip(lumas).zip(uv);
    let (ir, ib) = if BGRA {
        (2usize, 0usize)
    } else {
        (0usize, 2usize)
    };
    for (((t, b), (yt, yb)), c) in blocks {
        yt[0] = luma(t[ir], t[1], t[ib]);
        yt[1] = luma(t[ir + 4], t[5], t[ib + 4]);
        yb[0] = luma(b[ir], b[1], b[ib]);
        yb[1] = luma(b[ir + 4], b[5], b[ib + 4]);
        let sum = |i: usize| {
            i32::from(t[i]) + i32::from(t[i + 4]) + i32::from(b[i]) + i32::from(b[i + 4])
        };
        let rgb = (sum(ir), sum(1), sum(ib));
        c[0] = chroma(CB_R, CB_G, CB_B, rgb);
        c[1] = chroma(CR_R, CR_G, CR_B, rgb);
    }
}

/// Bit-exact AVX2 BT.709 studio-range row-pair converter (processes 8 pixels / 4 2×2 blocks
/// per iteration, falling back to scalar for any trailing `< 8` pixels).
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
unsafe fn nv12_row_pair_avx2<const BGRA: bool>(
    src: &[u8],
    w: usize,
    y_rows: &mut [u8],
    uv_row: &mut [u8],
) {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;

    let (top, bottom) = src.split_at(w * 4);
    let (y_top, y_bottom) = y_rows.split_at_mut(w);
    let simd_w = w & !7usize;

    // Deinterleave shuffle: from 4 pixels [c0,c1,c2,c3, ...] per 128-bit lane, extract
    // R0..3, G0..3, B0..3 into bytes 0..4, 4..8, 8..12 of each 128-bit lane.
    let shuf_rgb = if BGRA {
        _mm256_setr_epi8(
            2, 6, 10, 14, 1, 5, 9, 13, 0, 4, 8, 12, -1, -1, -1, -1, 2, 6, 10, 14, 1, 5, 9, 13, 0,
            4, 8, 12, -1, -1, -1, -1,
        )
    } else {
        _mm256_setr_epi8(
            0, 4, 8, 12, 1, 5, 9, 13, 2, 6, 10, 14, -1, -1, -1, -1, 0, 4, 8, 12, 1, 5, 9, 13, 2, 6,
            10, 14, -1, -1, -1, -1,
        )
    };
    let k_yr = _mm256_set1_epi32(Y_R);
    let k_yg = _mm256_set1_epi32(Y_G);
    let k_yb = _mm256_set1_epi32(Y_B);
    let k_y_round = _mm256_set1_epi32(1 << 14);
    let k_y_off = _mm256_set1_epi32(16);

    let k_cbr = _mm_set1_epi32(CB_R);
    let k_cbg = _mm_set1_epi32(CB_G);
    let k_cbb = _mm_set1_epi32(CB_B);
    let k_crr = _mm_set1_epi32(CR_R);
    let k_crg = _mm_set1_epi32(CR_G);
    let k_crb = _mm_set1_epi32(CR_B);
    let k_c_round = _mm_set1_epi32(1 << 16);
    let k_c_off = _mm_set1_epi32(128);

    // Pack 8 i32 luma values (already in 16..=235) into 8 contiguous u8 bytes.
    let pack8_u8 = |v: __m256i| -> u64 {
        let lo = _mm256_castsi256_si128(v);
        let hi = _mm256_extracti128_si256::<1>(v);
        let p16 = _mm_packs_epi32(lo, hi);
        let p8 = _mm_packus_epi16(p16, p16);
        _mm_cvtsi128_si64(p8) as u64
    };

    // Unpack 4+4 u8 channel bytes from bytes [offset..offset+4] of each 128-bit lane into
    // 8 i32s in lane order (pixels 0..7).
    let unpack_ch = |deint: __m256i, shift_bytes: i32| -> __m256i {
        let lo = _mm256_castsi256_si128(deint);
        let hi = _mm256_extracti128_si256::<1>(deint);
        let (lo_s, hi_s) = match shift_bytes {
            0 => (lo, hi),
            4 => (_mm_srli_si128::<4>(lo), _mm_srli_si128::<4>(hi)),
            _ => (_mm_srli_si128::<8>(lo), _mm_srli_si128::<8>(hi)),
        };
        let lo32 = _mm_cvtepu8_epi32(lo_s);
        let hi32 = _mm_cvtepu8_epi32(hi_s);
        _mm256_inserti128_si256::<1>(_mm256_castsi128_si256(lo32), hi32)
    };

    // Pairwise-sum 8 i32s (pixels 0..7) into 4 i32s (pairs [0+1, 2+3, 4+5, 6+7]).
    let pair_sum4 = |v: __m256i| -> __m128i {
        let lo = _mm256_castsi256_si128(v);
        let hi = _mm256_extracti128_si256::<1>(v);
        _mm_hadd_epi32(lo, hi)
    };

    let mut x = 0usize;
    while x < simd_w {
        let t_raw = _mm256_loadu_si256(top.as_ptr().add(x * 4).cast::<__m256i>());
        let b_raw = _mm256_loadu_si256(bottom.as_ptr().add(x * 4).cast::<__m256i>());
        let t_deint = _mm256_shuffle_epi8(t_raw, shuf_rgb);
        let b_deint = _mm256_shuffle_epi8(b_raw, shuf_rgb);

        let tr = unpack_ch(t_deint, 0);
        let tg = unpack_ch(t_deint, 4);
        let tb = unpack_ch(t_deint, 8);
        let br = unpack_ch(b_deint, 0);
        let bg = unpack_ch(b_deint, 4);
        let bb = unpack_ch(b_deint, 8);

        let yt = _mm256_add_epi32(
            _mm256_srai_epi32::<15>(_mm256_add_epi32(
                _mm256_add_epi32(
                    _mm256_add_epi32(_mm256_mullo_epi32(k_yr, tr), _mm256_mullo_epi32(k_yg, tg)),
                    _mm256_mullo_epi32(k_yb, tb),
                ),
                k_y_round,
            )),
            k_y_off,
        );
        let yb = _mm256_add_epi32(
            _mm256_srai_epi32::<15>(_mm256_add_epi32(
                _mm256_add_epi32(
                    _mm256_add_epi32(_mm256_mullo_epi32(k_yr, br), _mm256_mullo_epi32(k_yg, bg)),
                    _mm256_mullo_epi32(k_yb, bb),
                ),
                k_y_round,
            )),
            k_y_off,
        );

        std::ptr::write_unaligned(y_top.as_mut_ptr().add(x).cast::<u64>(), pack8_u8(yt));
        std::ptr::write_unaligned(y_bottom.as_mut_ptr().add(x).cast::<u64>(), pack8_u8(yb));

        let sr = pair_sum4(_mm256_add_epi32(tr, br));
        let sg = pair_sum4(_mm256_add_epi32(tg, bg));
        let sb = pair_sum4(_mm256_add_epi32(tb, bb));

        let cb = _mm_add_epi32(
            _mm_srai_epi32::<17>(_mm_add_epi32(
                _mm_add_epi32(
                    _mm_add_epi32(_mm_mullo_epi32(k_cbr, sr), _mm_mullo_epi32(k_cbg, sg)),
                    _mm_mullo_epi32(k_cbb, sb),
                ),
                k_c_round,
            )),
            k_c_off,
        );
        let cr = _mm_add_epi32(
            _mm_srai_epi32::<17>(_mm_add_epi32(
                _mm_add_epi32(
                    _mm_add_epi32(_mm_mullo_epi32(k_crr, sr), _mm_mullo_epi32(k_crg, sg)),
                    _mm_mullo_epi32(k_crb, sb),
                ),
                k_c_round,
            )),
            k_c_off,
        );
        // Interleave [cb0, cr0, cb1, cr1, cb2, cr2, cb3, cr3] into 8 bytes.
        let cb16 = _mm_packs_epi32(cb, cb);
        let cr16 = _mm_packs_epi32(cr, cr);
        let cb8 = _mm_packus_epi16(cb16, cb16);
        let cr8 = _mm_packus_epi16(cr16, cr16);
        let uv8 = _mm_unpacklo_epi8(cb8, cr8);
        let uv64 = _mm_cvtsi128_si64(uv8) as u64;
        std::ptr::write_unaligned(uv_row.as_mut_ptr().add(x).cast::<u64>(), uv64);

        x += 8;
    }

    if simd_w < w {
        let (ir, ib) = if BGRA {
            (2usize, 0usize)
        } else {
            (0usize, 2usize)
        };
        while x + 1 < w {
            let t0 = x * 4;
            let t1 = t0 + 4;
            y_top[x] = luma(top[t0 + ir], top[t0 + 1], top[t0 + ib]);
            y_top[x + 1] = luma(top[t1 + ir], top[t1 + 1], top[t1 + ib]);
            y_bottom[x] = luma(bottom[t0 + ir], bottom[t0 + 1], bottom[t0 + ib]);
            y_bottom[x + 1] = luma(bottom[t1 + ir], bottom[t1 + 1], bottom[t1 + ib]);
            let sum = |c: usize| {
                i32::from(top[t0 + c])
                    + i32::from(top[t1 + c])
                    + i32::from(bottom[t0 + c])
                    + i32::from(bottom[t1 + c])
            };
            let rgb = (sum(ir), sum(1), sum(ib));
            uv_row[x] = chroma(CB_R, CB_G, CB_B, rgb);
            uv_row[x + 1] = chroma(CR_R, CR_G, CR_B, rgb);
            x += 2;
        }
    }
}

fn pixels_to_nv12<const BGRA: bool>(pixels: &[u8], w: usize, y: &mut [u8], uv: &mut [u8]) {
    use rayon::prelude::*;
    const PAIR_GROUP: usize = 8;
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    let use_avx2 = std::is_x86_feature_detected!("avx2");
    y.par_chunks_mut(w * 2 * PAIR_GROUP)
        .zip(uv.par_chunks_mut(w * PAIR_GROUP))
        .zip(pixels.par_chunks(w * 8 * PAIR_GROUP))
        .for_each(|((y_strip, uv_strip), src_strip)| {
            for ((y_rows, uv_row), src) in y_strip
                .chunks_mut(w * 2)
                .zip(uv_strip.chunks_mut(w))
                .zip(src_strip.chunks(w * 8))
            {
                #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
                if use_avx2 {
                    // SAFETY: runtime feature check confirmed AVX2 support.
                    unsafe { nv12_row_pair_avx2::<BGRA>(src, w, y_rows, uv_row) };
                    continue;
                }
                nv12_row_pair_scalar::<BGRA>(src, w, y_rows, uv_row);
            }
        });
}

/// Convert a tightly packed RGBA frame, `w` pixels wide (`w` and the height even), to NV12:
/// `y` gets the full-size luma plane and `uv` the half-height interleaved chroma plane.
/// BT.709, studio range. Dispatches AVX2 on x86_64 and parallelizes across 8-row-pair strips.
pub(crate) fn rgba_to_nv12(rgba: &[u8], w: usize, y: &mut [u8], uv: &mut [u8]) {
    pixels_to_nv12::<false>(rgba, w, y, uv);
}

/// Direct BGRA -> NV12 conversion (eliminates intermediate 33 MB RGBA swizzle on 1:1 frames).
pub(crate) fn bgra_to_nv12(bgra: &[u8], w: usize, y: &mut [u8], uv: &mut [u8]) {
    pixels_to_nv12::<true>(bgra, w, y, uv);
}

/// The largest frame H.264 encoders take, by the High profile's level 5.2 and in practice:
/// no side over 4096 and no more pixels than 4096×2304.
const H264_MAX_SIDE: f64 = 4096.0;
const H264_MAX_PIXELS: f64 = 4096.0 * 2304.0;

/// `w`×`h` (even) as they are if an H.264 encoder takes that size, else shrunk to fit with the
/// same shape. A frame around a 4K take grows the picture past what any H.264 encoder takes,
/// and the export must still work: the framed picture comes out at the most H.264 can hold.
pub(crate) fn fit_h264(w: u32, h: u32) -> (u32, u32) {
    let (fw, fh) = (f64::from(w), f64::from(h));
    let k = (H264_MAX_SIDE / fw)
        .min(H264_MAX_SIDE / fh)
        .min((H264_MAX_PIXELS / (fw * fh)).sqrt());
    if k >= 1.0 {
        return (w, h);
    }
    let even = |v: f64| ((v * k / 2.0).floor() as u32 * 2).max(2);
    (even(fw), even(fh))
}

/// How far ahead of the video the export writes the soundtrack. AVAssetWriter (macOS) holds
/// video back until it has about a second more audio; Media Foundation needs no lead.
pub(crate) const AUDIO_LEAD_SECS: f64 = if cfg!(target_os = "macos") { 1.5 } else { 0.0 };

/// The most bits per second we ask of an encoder: 65 Mbps covers razor-sharp 4K 60 fps UI
/// recordings while staying safely within H.264 High Level 5.1/5.2 hardware budgets on all GPUs.
const MAX_BITRATE: u32 = 65_000_000;

/// Map the 40-100 quality slider to an H.264 average bitrate for this size/rate using a
/// sublinear pixel & FPS curve (screencasts have high temporal redundancy, so linear 4K60
/// scaling overflows older hardware encoders while starving 720p text).
pub(crate) fn bitrate(w: u32, h: u32, fps: u32, quality: u8) -> u32 {
    let q = f64::from(quality.clamp(40, 100));
    // Base bitrate at 1080p @ 30 fps: ~2.6 Mbps (q=40) up to ~14.5 Mbps (q=100).
    let base_1080p30 = 2_600_000.0 + (q - 40.0) / 60.0 * 11_900_000.0;
    let px_scale = (f64::from(w) * f64::from(h) / (1920.0 * 1080.0))
        .max(0.05)
        .powf(0.85);
    let fps_scale = (f64::from(fps.max(1)) / 30.0).powf(0.75);
    let bits = base_1080p30 * px_scale * fps_scale;
    (bits as u32).clamp(1_500_000, MAX_BITRATE)
}

/// Pure-Rust ISO BMFF post-pass ensuring every Windows MP4 has:
/// 1. `ftyp` -> `moov` -> `mdat` (`+faststart` for instant progressive web/Discord playback)
/// 2. An explicit `colr` (`nclx` BT.709 limited-range 1-1-1) box inside `avc1`, preventing
///    sub-720p players from guessing BT.601 and shifting UI colors.
#[cfg(any(windows, test))]
pub(crate) fn finalize_mp4_faststart_and_colr(path: &std::path::Path) -> Result<(), String> {
    use std::fs::File;
    use std::io::{Read, Seek, SeekFrom, Write};

    let mut file = File::open(path).map_err(|e| format!("open mp4: {e}"))?;
    let file_len = file.metadata().map_err(|e| format!("stat mp4: {e}"))?.len();
    if file_len < 16 {
        return Ok(());
    }

    // 1. Scan top-level boxes.
    #[derive(Clone, Copy)]
    struct TopBox {
        offset: u64,
        size: u64,
        kind: [u8; 4],
    }
    let mut boxes = Vec::new();
    let mut pos = 0u64;
    let mut hdr = [0u8; 16];
    while pos + 8 <= file_len {
        file.seek(SeekFrom::Start(pos))
            .map_err(|e| format!("seek mp4: {e}"))?;
        file.read_exact(&mut hdr[..8])
            .map_err(|e| format!("read box hdr: {e}"))?;
        let raw_size = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let kind = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let size = match raw_size {
            0 => file_len - pos,
            1 => {
                if pos + 16 > file_len {
                    break;
                }
                file.read_exact(&mut hdr[8..16])
                    .map_err(|e| format!("read ext size: {e}"))?;
                u64::from_be_bytes([
                    hdr[8], hdr[9], hdr[10], hdr[11], hdr[12], hdr[13], hdr[14], hdr[15],
                ])
            }
            n if n < 8 => return Ok(()),
            n => n,
        };
        if size < 8 || pos.saturating_add(size) > file_len {
            return Ok(());
        }
        boxes.push(TopBox {
            offset: pos,
            size,
            kind,
        });
        pos += size;
    }

    let Some(moov_idx) = boxes.iter().position(|b| &b.kind == b"moov") else {
        return Ok(());
    };
    let Some(mdat_idx) = boxes.iter().position(|b| &b.kind == b"mdat") else {
        return Ok(());
    };
    let moov_box = boxes[moov_idx];
    // Safety guard: never load a malformed giant moov into RAM.
    if moov_box.size > 64 * 1024 * 1024 {
        return Ok(());
    }
    let mut moov = vec![0u8; moov_box.size as usize];
    file.seek(SeekFrom::Start(moov_box.offset))
        .map_err(|e| format!("seek moov: {e}"))?;
    file.read_exact(&mut moov)
        .map_err(|e| format!("read moov: {e}"))?;

    // 2. Inject BT.709 `colr` (`nclx`) inside `avc1` if missing.
    let colr_injected = inject_colr_bt709(&mut moov);
    let moov_after_mdat = moov_idx > mdat_idx;
    if !moov_after_mdat && !colr_injected {
        return Ok(());
    }

    // 3. Compute exact byte shift for `mdat` (and any chunks before original `moov`).
    let delta: i64 = if moov_after_mdat {
        moov.len() as i64
    } else {
        moov.len() as i64 - moov_box.size as i64
    };
    if !patch_chunk_offsets(&mut moov, delta) {
        // An stco offset would overflow u32::MAX (e.g. >4 GB MP4 with 32-bit stco): leave
        // the original valid MP4 untouched rather than corrupting chunk offsets.
        return Ok(());
    }

    // 4. Write `ftyp` (if first) + `moov` + remaining boxes to sibling temp file, then swap.
    let tmp = path.with_extension("faststart.tmp");
    let write_res = (|| -> Result<(), String> {
        let mut out = File::create(&tmp).map_err(|e| format!("create faststart tmp: {e}"))?;
        let mut inserted_moov = false;
        for (i, &b) in boxes.iter().enumerate() {
            if i == moov_idx {
                continue;
            }
            if !inserted_moov && &b.kind != b"ftyp" {
                out.write_all(&moov)
                    .map_err(|e| format!("write moov: {e}"))?;
                inserted_moov = true;
            }
            file.seek(SeekFrom::Start(b.offset))
                .map_err(|e| format!("seek copy: {e}"))?;
            let mut limited = (&mut file).take(b.size);
            std::io::copy(&mut limited, &mut out).map_err(|e| format!("copy box: {e}"))?;
        }
        if !inserted_moov {
            out.write_all(&moov)
                .map_err(|e| format!("write moov: {e}"))?;
        }
        out.flush().map_err(|e| format!("flush faststart: {e}"))?;
        Ok(())
    })();
    drop(file);
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("replace faststart mp4: {e}"));
    }
    Ok(())
}

/// 19-byte ISO BMFF `colr` box (`nclx`: BT.709 primaries=1, BT.709 transfer=1, BT.709 matrix=1,
/// studio/limited range=0).
#[cfg(any(windows, test))]
const COLR_BT709_BOX: [u8; 19] = [
    0, 0, 0, 19, // size = 19
    b'c', b'o', b'l', b'r', // type = "colr"
    b'n', b'c', b'l', b'x', // colour_type = "nclx"
    0, 1, // colour_primaries = 1 (BT.709)
    0, 1, // transfer_characteristics = 1 (BT.709)
    0, 1, // matrix_coefficients = 1 (BT.709)
    0, // full_range_flag = 0 (studio range 16..235)
];

#[cfg(any(windows, test))]
fn read_box_32(buf: &[u8], off: usize) -> Option<(usize, [u8; 4])> {
    if off + 8 > buf.len() {
        return None;
    }
    let sz = u32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]) as usize;
    if sz < 8 || off + sz > buf.len() {
        return None;
    }
    let kind = [buf[off + 4], buf[off + 5], buf[off + 6], buf[off + 7]];
    Some((sz, kind))
}

#[cfg(any(windows, test))]
fn add_box_size_32(buf: &mut [u8], off: usize, delta: usize) {
    let old = u32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]);
    let new = old.saturating_add(delta as u32);
    buf[off..off + 4].copy_from_slice(&new.to_be_bytes());
}

/// Walk `moov` and insert `COLR_BT709_BOX` into any `avc1` sample entry lacking a `colr` child.
/// Returns `true` if `moov` was modified.
#[cfg(any(windows, test))]
fn inject_colr_bt709(moov: &mut Vec<u8>) -> bool {
    // Only handle standard 32-bit sized `moov` boxes.
    let Some((moov_sz, moov_kind)) = read_box_32(moov, 0) else {
        return false;
    };
    if &moov_kind != b"moov" || moov_sz != moov.len() {
        return false;
    }

    // Collect insertion points (offset of `avc1` end + ancestor offsets to grow by 19).
    let mut insertions: Vec<(usize, Vec<usize>)> = Vec::new();
    let mut trak_off = 8usize;
    while let Some((trak_sz, trak_kind)) = read_box_32(moov, trak_off) {
        if &trak_kind == b"trak" {
            let mut c1 = trak_off + 8;
            while c1 < trak_off + trak_sz {
                let Some((sz1, k1)) = read_box_32(moov, c1) else {
                    break;
                };
                if &k1 == b"mdia" {
                    let mut c2 = c1 + 8;
                    while c2 < c1 + sz1 {
                        let Some((sz2, k2)) = read_box_32(moov, c2) else {
                            break;
                        };
                        if &k2 == b"minf" {
                            let mut c3 = c2 + 8;
                            while c3 < c2 + sz2 {
                                let Some((sz3, k3)) = read_box_32(moov, c3) else {
                                    break;
                                };
                                if &k3 == b"stbl" {
                                    let mut c4 = c3 + 8;
                                    while c4 < c3 + sz3 {
                                        let Some((sz4, k4)) = read_box_32(moov, c4) else {
                                            break;
                                        };
                                        if &k4 == b"stsd" && sz4 >= 16 {
                                            // FullBox header (12) + entry_count (4) = 16 bytes.
                                            let mut entry_off = c4 + 16;
                                            while entry_off < c4 + sz4 {
                                                let Some((esz, ekind)) =
                                                    read_box_32(moov, entry_off)
                                                else {
                                                    break;
                                                };
                                                if &ekind == b"avc1" && esz >= 86 {
                                                    let mut child = entry_off + 86;
                                                    let mut has_colr = false;
                                                    while child < entry_off + esz {
                                                        let Some((csz, ckind)) =
                                                            read_box_32(moov, child)
                                                        else {
                                                            break;
                                                        };
                                                        if &ckind == b"colr" {
                                                            has_colr = true;
                                                            break;
                                                        }
                                                        child += csz;
                                                    }
                                                    if !has_colr {
                                                        insertions.push((
                                                            entry_off + esz,
                                                            vec![
                                                                0, trak_off, c1, c2, c3, c4,
                                                                entry_off,
                                                            ],
                                                        ));
                                                    }
                                                }
                                                entry_off += esz;
                                            }
                                        }
                                        c4 += sz4;
                                    }
                                }
                                c3 += sz3;
                            }
                        }
                        c2 += sz2;
                    }
                }
                c1 += sz1;
            }
        }
        trak_off += trak_sz;
    }

    if insertions.is_empty() {
        return false;
    }
    // Apply from back to front so earlier offsets stay valid.
    for (insert_at, ancestors) in insertions.into_iter().rev() {
        moov.splice(insert_at..insert_at, COLR_BT709_BOX);
        for off in ancestors {
            add_box_size_32(moov, off, COLR_BT709_BOX.len());
        }
    }
    true
}

/// Recursively patch every `stco` (32-bit) and `co64` (64-bit) chunk offset table inside `moov`
/// by `delta` bytes. Returns `false` if any 32-bit `stco` offset would overflow `u32::MAX`.
#[cfg(any(windows, test))]
fn patch_chunk_offsets(moov: &mut [u8], delta: i64) -> bool {
    if delta == 0 {
        return true;
    }
    fn walk(buf: &mut [u8], start: usize, end: usize, delta: i64) -> bool {
        let mut off = start;
        while off + 8 <= end {
            let Some((sz, kind)) = read_box_32(buf, off) else {
                break;
            };
            let box_end = (off + sz).min(end);
            match &kind {
                b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" | b"edts" => {
                    if !walk(buf, off + 8, box_end, delta) {
                        return false;
                    }
                }
                b"stco" if box_end >= off + 16 => {
                    let count = u32::from_be_bytes([
                        buf[off + 12],
                        buf[off + 13],
                        buf[off + 14],
                        buf[off + 15],
                    ]) as usize;
                    if off + 16 + count * 4 <= box_end {
                        for i in 0..count {
                            let p = off + 16 + i * 4;
                            let old = i64::from(u32::from_be_bytes([
                                buf[p],
                                buf[p + 1],
                                buf[p + 2],
                                buf[p + 3],
                            ]));
                            let new = old + delta;
                            let Ok(v) = u32::try_from(new) else {
                                return false;
                            };
                            buf[p..p + 4].copy_from_slice(&v.to_be_bytes());
                        }
                    }
                }
                b"co64" if box_end >= off + 16 => {
                    let count = u32::from_be_bytes([
                        buf[off + 12],
                        buf[off + 13],
                        buf[off + 14],
                        buf[off + 15],
                    ]) as usize;
                    if off + 16 + count * 8 <= box_end {
                        for i in 0..count {
                            let p = off + 16 + i * 8;
                            let old = u64::from_be_bytes([
                                buf[p],
                                buf[p + 1],
                                buf[p + 2],
                                buf[p + 3],
                                buf[p + 4],
                                buf[p + 5],
                                buf[p + 6],
                                buf[p + 7],
                            ]);
                            let new = if delta >= 0 {
                                old.checked_add(delta as u64)
                            } else {
                                old.checked_sub(delta.unsigned_abs())
                            };
                            let Some(v) = new else {
                                return false;
                            };
                            buf[p..p + 8].copy_from_slice(&v.to_be_bytes());
                        }
                    }
                }
                _ => {}
            }
            off += sz;
        }
        true
    }
    let len = moov.len();
    walk(moov, 0, len, delta)
}

#[cfg(windows)]
mod imp {
    use super::{bgra_to_nv12, bitrate, finalize_mp4_faststart_and_colr, rgba_to_nv12};
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;
    use windows::core::{Interface, GUID, PCWSTR};
    use windows::Win32::Foundation::{S_FALSE, S_OK};
    use windows::Win32::Media::MediaFoundation::{
        CODECAPI_AVEncCommonMaxBitRate, CODECAPI_AVEncCommonMeanBitRate,
        CODECAPI_AVEncCommonQualityVsSpeed, CODECAPI_AVEncCommonRateControlMode,
        CODECAPI_AVEncH264CABACEnable, CODECAPI_AVEncMPVDefaultBPictureCount,
        CODECAPI_AVEncMPVGOPSize, IMFAttributes, IMFByteStream, IMFMediaBuffer, IMFMediaType,
        IMFSinkWriter, IMFTransform, MFAudioFormat_AAC, MFAudioFormat_PCM, MFCreateAttributes,
        MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFCreateSinkWriterFromURL,
        MFMediaType_Audio, MFMediaType_Video, MFStartup, MFT_ENUM_HARDWARE_URL_Attribute,
        MFVideoFormat_H264, MFVideoFormat_NV12, MFVideoInterlace_Progressive, MFSTARTUP_FULL,
        MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT,
        MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_AVG_BITRATE,
        MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
        MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
        MF_MT_TRANSFER_FUNCTION, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES,
        MF_MT_YUV_MATRIX, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, MF_VERSION,
    };
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

    /// `eAVEncH264VProfile_High`.
    const H264_PROFILE_HIGH: u32 = 100;
    /// `eAVEncH264VProfile_Main` (used on software fallback so weak CPUs encode faster).
    const H264_PROFILE_MAIN: u32 = 77;
    /// Speed bias on software H.264 fallback (0 = fastest, 100 = slowest quality).
    const SOFTWARE_QUALITY_VS_SPEED: u32 = 30;
    /// `eAVEncCommonRateControlMode_PeakConstrainedVBR`: hold average bitrate while bounding
    /// transient zoom bursts so decoders and software MFTs stay predictable.
    const RATE_CONTROL_PEAK_VBR: u32 = 1;
    /// `eAVEncCommonRateControlMode_UnconstrainedVBR`: fallback when PeakConstrainedVBR is
    /// rejected by a vendor driver.
    const RATE_CONTROL_VBR: u32 = 2;
    /// `MFVideoPrimaries_BT709`.
    const PRIMARIES_BT709: u32 = 2;
    /// `MFVideoTransFunc_709`.
    const TRANSFER_BT709: u32 = 5;
    /// `MFVideoTransferMatrix_BT709`.
    const MATRIX_BT709: u32 = 1;
    /// `MFNominalRange_16_235` (studio range).
    const RANGE_16_235: u32 = 2;
    /// Seconds between keyframes: a player can seek to any of them.
    const KEYFRAME_SECONDS: u32 = 2;
    /// `MF_E_TOPO_CODEC_NOT_FOUND` (common on Windows N/KN editions without Media Feature Pack).
    const MF_E_TOPO_CODEC_NOT_FOUND: i32 = 0xC00D_5212u32 as i32;

    /// RAII COM apartment guard: balances `CoInitializeEx` on export worker threads.
    struct ComGuard {
        should_uninit: bool,
    }

    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                // SAFETY: matches a successful S_OK / S_FALSE `CoInitializeEx` on this thread.
                unsafe { CoUninitialize() };
            }
        }
    }

    /// A Media Foundation result with its error as text.
    fn ok<T>(r: windows::core::Result<T>) -> Result<T, String> {
        r.map_err(|e| {
            if e.code().0 == MF_E_TOPO_CODEC_NOT_FOUND {
                "Windows H.264 video encoder is missing. On Windows N/KN editions, install the \
                 Windows Media Feature Pack in Settings -> Optional features."
                    .into()
            } else {
                e.to_string()
            }
        })
    }

    /// Soundtrack sample rate (the mixer renders at this rate).
    const AUDIO_RATE: u32 = vuoom_audio::OUTPUT_RATE;
    /// AAC bitrate in bytes per second (192 kbps; the encoder accepts 12/16/20/24 k).
    const AAC_BYTES_PER_SEC: u32 = 24_000;

    /// Add an AAC output stream fed 16-bit stereo PCM. Returns its stream index.
    ///
    /// # Safety
    /// `writer` must be a sink writer that has not begun writing.
    unsafe fn add_audio_stream(writer: &IMFSinkWriter) -> windows::core::Result<u32> {
        // SAFETY: guaranteed by the caller; the media types are fresh and owned here.
        unsafe {
            let out = MFCreateMediaType()?;
            out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            out.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
            out.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            out.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_RATE)?;
            out.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
            out.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, AAC_BYTES_PER_SEC)?;
            let stream = writer.AddStream(&out)?;

            let inp = MFCreateMediaType()?;
            inp.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            inp.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
            inp.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            inp.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_RATE)?;
            inp.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
            inp.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
            inp.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, AUDIO_RATE * 4)?;
            writer.SetInputMediaType(stream, &inp, None::<&IMFAttributes>)?;
            Ok(stream)
        }
    }

    /// `MF_MT_FRAME_SIZE` / `MF_MT_FRAME_RATE` pack two u32s into one u64 attribute.
    fn pack2(hi: u32, lo: u32) -> u64 {
        (u64::from(hi) << 32) | u64::from(lo)
    }

    /// A progressive, square-pixel video type of `subtype`, tagged BT.709 studio range (what
    /// [`rgba_to_nv12`] produces, and what the encoder then writes into the stream).
    ///
    /// # Safety
    /// Media Foundation must be started in this process (see [`ensure_mf`]).
    unsafe fn video_type(subtype: &GUID, w: u32, h: u32, fps: u32) -> Result<IMFMediaType, String> {
        // SAFETY: a fresh media type, owned here; every pointer outlives its call.
        unsafe {
            let t = ok(MFCreateMediaType())?;
            ok(t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video))?;
            ok(t.SetGUID(&MF_MT_SUBTYPE, subtype))?;
            ok(t.SetUINT64(&MF_MT_FRAME_SIZE, pack2(w, h)))?;
            ok(t.SetUINT64(&MF_MT_FRAME_RATE, pack2(fps, 1)))?;
            ok(t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack2(1, 1)))?;
            let progressive = MFVideoInterlace_Progressive.0 as u32;
            ok(t.SetUINT32(&MF_MT_INTERLACE_MODE, progressive))?;
            ok(t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, PRIMARIES_BT709))?;
            ok(t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, TRANSFER_BT709))?;
            ok(t.SetUINT32(&MF_MT_YUV_MATRIX, MATRIX_BT709))?;
            ok(t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, RANGE_16_235))?;
            Ok(t)
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Tuning {
        /// Full screencast tuning: PeakConstrainedVBR, MaxBitRate = 1.5x, CABAC, 0 B-frames, 2s GOP.
        Full,
        /// Basic tuning: UnconstrainedVBR, MeanBitRate, 2s GOP (keeps High/Main profile + GOP
        /// on older Intel QSV/AMF drivers that reject MaxBitRate or B-frame count).
        Basic,
        /// Untuned encoder defaults.
        Default,
    }

    /// The encoder settings the sink writer hands the H.264 encoder.
    ///
    /// # Safety
    /// Media Foundation must be started in this process (see [`ensure_mf`]).
    unsafe fn encoder_params(
        bitrate: u32,
        fps: u32,
        tuning: Tuning,
        fast_software: bool,
    ) -> Result<Option<IMFAttributes>, String> {
        if matches!(tuning, Tuning::Default) {
            return Ok(None);
        }
        // SAFETY: a fresh attribute store, owned here; every pointer outlives its call.
        unsafe {
            let mut attrs: Option<IMFAttributes> = None;
            ok(MFCreateAttributes(&mut attrs, 7))?;
            let attrs = attrs.ok_or("encoder attributes")?;
            let gop = fps.max(1) * KEYFRAME_SECONDS;
            match tuning {
                Tuning::Full => {
                    ok(attrs
                        .SetUINT32(&CODECAPI_AVEncCommonRateControlMode, RATE_CONTROL_PEAK_VBR))?;
                    ok(attrs.SetUINT32(&CODECAPI_AVEncCommonMeanBitRate, bitrate))?;
                    let peak = (u64::from(bitrate) * 3 / 2).min(80_000_000) as u32;
                    ok(attrs.SetUINT32(&CODECAPI_AVEncCommonMaxBitRate, peak))?;
                    ok(attrs.SetUINT32(&CODECAPI_AVEncMPVGOPSize, gop))?;
                    let _ = attrs.SetUINT32(&CODECAPI_AVEncH264CABACEnable, 1);
                    let _ = attrs.SetUINT32(&CODECAPI_AVEncMPVDefaultBPictureCount, 0);
                }
                Tuning::Basic => {
                    ok(attrs.SetUINT32(&CODECAPI_AVEncCommonRateControlMode, RATE_CONTROL_VBR))?;
                    ok(attrs.SetUINT32(&CODECAPI_AVEncCommonMeanBitRate, bitrate))?;
                    ok(attrs.SetUINT32(&CODECAPI_AVEncMPVGOPSize, gop))?;
                }
                Tuning::Default => unreachable!(),
            }
            if fast_software {
                ok(attrs.SetUINT32(
                    &CODECAPI_AVEncCommonQualityVsSpeed,
                    SOFTWARE_QUALITY_VS_SPEED,
                ))?;
            }
            Ok(Some(attrs))
        }
    }

    /// Inspect the instantiated encoder MFT to verify whether Media Foundation actually picked
    /// a hardware transform (rather than silently falling back to Microsoft's software H.264 MFT).
    unsafe fn is_actual_hardware_mft(writer: &IMFSinkWriter, stream: u32) -> bool {
        // SAFETY: querying the stream's transform service and checking its hardware URL attribute.
        unsafe {
            let mut raw: *mut std::ffi::c_void = std::ptr::null_mut();
            if writer
                .GetServiceForStream(stream, &GUID::zeroed(), &IMFTransform::IID, &mut raw)
                .is_err()
                || raw.is_null()
            {
                return false;
            }
            let mft = IMFTransform::from_raw(raw);
            let Ok(attrs) = mft.GetAttributes() else {
                return false;
            };
            attrs
                .GetStringLength(&MFT_ENUM_HARDWARE_URL_Attribute)
                .is_ok()
        }
    }

    /// One way of asking for an encoder; [`Mp4Encoder::new`] tries them best first.
    #[derive(Clone, Copy, Debug)]
    struct Setup {
        /// Let the sink writer pick a hardware encoder.
        hardware: bool,
        /// Encoder parameter tier.
        tuning: Tuning,
        /// Add the AAC soundtrack stream.
        audio: bool,
    }

    /// One-time Media Foundation startup (per process) + per-thread RAII COM guard.
    fn ensure_mf() -> Result<ComGuard, String> {
        static START: OnceLock<Result<(), String>> = OnceLock::new();
        // SAFETY: standard COM/MF initialization.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let guard = ComGuard {
            should_uninit: hr == S_OK || hr == S_FALSE,
        };
        START
            .get_or_init(|| {
                // SAFETY: MFStartup with the SDK version constant.
                unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.map_err(|e| e.to_string())
            })
            .clone()?;
        Ok(guard)
    }

    /// A streaming H.264/MP4 encoder: feed RGBA/BGRA frames in order, then [`Mp4Encoder::finish`].
    pub struct Mp4Encoder {
        writer: IMFSinkWriter,
        path: PathBuf,
        stream: u32,
        /// The AAC stream, when the file carries a soundtrack.
        audio: Option<u32>,
        w: u32,
        h: u32,
        fps: i64,
        hardware: bool,
        /// Last encoded NV12 `IMFMediaBuffer`, COM-retained for zero-copy [`Self::write_repeat`].
        last_buf: std::cell::RefCell<Option<IMFMediaBuffer>>,
        /// Buffered stereo PCM16 samples coalesced to ~4096 frames before submitting to AAC.
        audio_pending: std::cell::RefCell<(u64, Vec<i16>)>,
        _com: ComGuard,
    }

    impl Mp4Encoder {
        /// Create the sink writer for `path` and configure H.264 out / NV12 in, trying a
        /// verified hardware encoder first (Full -> Basic -> Default tuning), then speed-tuned
        /// software (Full -> Basic -> Default). With `audio`, an AAC stream is added too; if no
        /// setup accepts it, the file is video-only (see [`Self::has_audio`]).
        pub fn new(
            path: &Path,
            w: u32,
            h: u32,
            fps: u32,
            quality: u8,
            audio: bool,
        ) -> Result<Self, String> {
            Self::new_inner(path, w, h, fps, quality, audio, false)
        }

        /// Create a software-only H.264 encoder (used as a transparent runtime fallback when a
        /// hardware MFT succeeds setup lazily and then fails on frame 0).
        pub fn new_software(
            path: &Path,
            w: u32,
            h: u32,
            fps: u32,
            quality: u8,
            audio: bool,
        ) -> Result<Self, String> {
            Self::new_inner(path, w, h, fps, quality, audio, true)
        }

        fn new_inner(
            path: &Path,
            w: u32,
            h: u32,
            fps: u32,
            quality: u8,
            audio: bool,
            force_software: bool,
        ) -> Result<Self, String> {
            if w < 2 || h < 2 || !w.is_multiple_of(2) || !h.is_multiple_of(2) {
                return Err(format!("MP4 needs even dimensions, got {w}x{h}"));
            }
            let soundtracks: &[bool] = if audio { &[true, false] } else { &[false] };
            let encoders: &[(bool, Tuning)] = if force_software {
                &[
                    (false, Tuning::Full),
                    (false, Tuning::Basic),
                    (false, Tuning::Default),
                ]
            } else {
                &[
                    (true, Tuning::Full),
                    (true, Tuning::Basic),
                    (true, Tuning::Default),
                    (false, Tuning::Full),
                    (false, Tuning::Basic),
                    (false, Tuning::Default),
                ]
            };
            let mut last = String::new();
            for &audio in soundtracks {
                for &(hardware, tuning) in encoders {
                    let setup = Setup {
                        hardware,
                        tuning,
                        audio,
                    };
                    match Self::with_setup(path, w, h, fps, quality, setup) {
                        Ok(enc) => {
                            tracing::info!(
                                "MP4 encoder ready: {w}x{h} at {fps} fps, hardware={}, {setup:?}",
                                enc.hardware
                            );
                            return Ok(enc);
                        }
                        Err(e) => {
                            tracing::warn!("MP4 encoder setup failed ({setup:?}): {e}");
                            let _ = std::fs::remove_file(path);
                            last = e;
                        }
                    }
                }
            }
            // The usual cause on an otherwise working PC: a frame bigger than its H.264
            // encoders take (without a recent GPU they top out around 4K at 30 fps).
            if w > 1920 || h > 1088 || fps > 30 {
                return Err(format!(
                    "This computer's video encoder can't make an MP4 of {w} x {h} at {fps} fps. \
                     Try a smaller width or a lower frame rate. ({last})"
                ));
            }
            Err(last)
        }

        /// Whether this encoder is backed by a verified hardware MFT.
        pub fn is_hardware(&self) -> bool {
            self.hardware
        }

        /// Whether the file carries a soundtrack.
        pub fn has_audio(&self) -> bool {
            self.audio.is_some()
        }

        #[inline]
        fn pts_hns(&self, index: u32) -> i64 {
            (i64::from(index) * 10_000_000 + self.fps / 2) / self.fps
        }

        fn with_setup(
            path: &Path,
            w: u32,
            h: u32,
            fps: u32,
            quality: u8,
            setup: Setup,
        ) -> Result<Self, String> {
            let com = ensure_mf()?;
            let wide: Vec<u16> = path
                .as_os_str()
                .to_string_lossy()
                .encode_utf16()
                .chain([0u16])
                .collect();
            let rate = bitrate(w, h, fps, quality);

            // SAFETY: standard sink-writer setup; all pointers outlive the calls.
            unsafe {
                let mut attrs: Option<IMFAttributes> = None;
                ok(MFCreateAttributes(&mut attrs, 1))?;
                let attrs = attrs.ok_or("sink writer attributes")?;
                let hardware = u32::from(setup.hardware);
                ok(attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, hardware))?;
                // Note: do NOT set MF_MPEG4SINK_MOOV_BEFORE_MDAT on MFCreateSinkWriterFromURL
                // because URL-backed byte streams are write-only, causing Finalize() to fail
                // with E_ACCESSDENIED (0x80070005). `finalize_mp4_faststart_and_colr` handles
                // both `+faststart` (`moov` before `mdat`) and BT.709 `colr` injection safely.
                let writer = MFCreateSinkWriterFromURL(
                    PCWSTR(wide.as_ptr()),
                    None::<&IMFByteStream>,
                    &attrs,
                )
                .map_err(|e| format!("create MP4 writer: {e}"))?;

                let out = video_type(&MFVideoFormat_H264, w, h, fps)?;
                ok(out.SetUINT32(&MF_MT_AVG_BITRATE, rate))?;
                if !matches!(setup.tuning, Tuning::Default) {
                    let profile = if setup.hardware {
                        H264_PROFILE_HIGH
                    } else {
                        H264_PROFILE_MAIN
                    };
                    ok(out.SetUINT32(&MF_MT_MPEG2_PROFILE, profile))?;
                }
                let stream = writer
                    .AddStream(&out)
                    .map_err(|e| format!("H.264 stream: {e}"))?;

                let inp = video_type(&MFVideoFormat_NV12, w, h, fps)?;
                // Positive stride = top-down rows, one byte per pixel in the luma plane.
                ok(inp.SetUINT32(&MF_MT_DEFAULT_STRIDE, w))?;
                let params = encoder_params(rate, fps, setup.tuning, !setup.hardware)?;
                writer
                    .SetInputMediaType(stream, &inp, params.as_ref())
                    .map_err(|e| format!("NV12 input not accepted: {e}"))?;

                // Verify that hardware=true actually instantiated a hardware MFT. If MF
                // silently fell back to software, bail out so we enter the software branch
                // with `H264_PROFILE_MAIN` + `SOFTWARE_QUALITY_VS_SPEED = 30`.
                let actual_hardware = if setup.hardware {
                    is_actual_hardware_mft(&writer, stream)
                } else {
                    false
                };
                if setup.hardware && !actual_hardware {
                    return Err("hardware MFT unavailable (silent software fallback)".into());
                }

                let audio = if setup.audio {
                    let added = add_audio_stream(&writer);
                    Some(added.map_err(|e| format!("AAC stream: {e}"))?)
                } else {
                    None
                };

                ok(writer.BeginWriting())?;
                Ok(Self {
                    writer,
                    path: path.to_path_buf(),
                    stream,
                    audio,
                    w,
                    h,
                    fps: i64::from(fps.max(1)),
                    hardware: actual_hardware,
                    last_buf: std::cell::RefCell::new(None),
                    audio_pending: std::cell::RefCell::new((0, Vec::new())),
                    _com: com,
                })
            }
        }

        fn submit_buffer(&self, buffer: &IMFMediaBuffer, index: u32) -> Result<(), String> {
            let pts = self.pts_hns(index);
            let dur = (self.pts_hns(index + 1) - pts).max(1);
            // SAFETY: valid initialized sample and ref-counted MF buffer.
            unsafe {
                let sample = ok(MFCreateSample())?;
                ok(sample.AddBuffer(buffer))?;
                ok(sample.SetSampleTime(pts))?;
                ok(sample.SetSampleDuration(dur))?;
                self.writer
                    .WriteSample(self.stream, &sample)
                    .map_err(|e| format!("encode frame {index}: {e}"))?;
            }
            Ok(())
        }

        fn write_pixels<const BGRA: bool>(&self, pixels: &[u8], index: u32) -> Result<(), String> {
            let (w, h) = (self.w as usize, self.h as usize);
            if pixels.len() != w * h * 4 {
                return Err("frame is not the encoder's size".into());
            }
            let nv12_len = w * h * 3 / 2;
            // Convert directly into the locked MF buffer (eliminates 12.4 MB extra memcpy/frame).
            // SAFETY: buffer is locked, written within exact NV12 bounds, unlocked before use.
            let buffer = unsafe {
                let buffer = ok(MFCreateMemoryBuffer(nv12_len as u32))?;
                let mut ptr: *mut u8 = std::ptr::null_mut();
                ok(buffer.Lock(&mut ptr, None, None))?;
                let dst = std::slice::from_raw_parts_mut(ptr, nv12_len);
                let (y, uv) = dst.split_at_mut(w * h);
                if BGRA {
                    bgra_to_nv12(pixels, w, y, uv);
                } else {
                    rgba_to_nv12(pixels, w, y, uv);
                }
                ok(buffer.Unlock())?;
                ok(buffer.SetCurrentLength(nv12_len as u32))?;
                buffer
            };
            self.submit_buffer(&buffer, index)?;
            *self.last_buf.borrow_mut() = Some(buffer);
            Ok(())
        }

        /// Encode one RGBA frame of exactly the encoder's size (tightly packed rows).
        pub fn write_rgba(&self, rgba: &[u8], index: u32) -> Result<(), String> {
            self.write_pixels::<false>(rgba, index)
        }

        /// Encode one BGRA frame directly to NV12 (zero intermediate RGBA swizzle).
        pub fn write_bgra(&self, bgra: &[u8], index: u32) -> Result<(), String> {
            self.write_pixels::<true>(bgra, index)
        }

        /// Re-emit the previously converted NV12 `IMFMediaBuffer` at `index` (zero-copy,
        /// zero-alloc strict CFR without GPU compositing or RGBA->NV12 conversion).
        pub fn write_repeat(&self, index: u32) -> Result<(), String> {
            let buf = self.last_buf.borrow();
            let Some(buffer) = buf.as_ref() else {
                return Err("no previous frame to repeat".into());
            };
            self.submit_buffer(buffer, index)
        }

        fn flush_audio_samples(&self, samples: &[i16], start: u64) -> Result<(), String> {
            let Some(stream) = self.audio else {
                return Ok(());
            };
            if samples.is_empty() {
                return Ok(());
            }
            let Ok(len) = u32::try_from(samples.len() * 2) else {
                return Err("audio chunk too large".into());
            };
            let rate = i64::from(AUDIO_RATE);
            let hns = |frames: i64| frames * 10_000_000 / rate;
            let first = start as i64;
            let count = (samples.len() / 2) as i64;
            // SAFETY: buffer is locked, filled within bounds, unlocked before use.
            unsafe {
                let buffer = MFCreateMemoryBuffer(len).map_err(|e| e.to_string())?;
                let mut ptr: *mut u8 = std::ptr::null_mut();
                buffer
                    .Lock(&mut ptr, None, None)
                    .map_err(|e| e.to_string())?;
                let dst = std::slice::from_raw_parts_mut(ptr, len as usize);
                #[cfg(target_endian = "little")]
                {
                    let src =
                        std::slice::from_raw_parts(samples.as_ptr().cast::<u8>(), len as usize);
                    dst.copy_from_slice(src);
                }
                #[cfg(not(target_endian = "little"))]
                for (d, s) in dst.as_chunks_mut::<2>().0.iter_mut().zip(samples) {
                    *d = s.to_le_bytes();
                }
                buffer.Unlock().map_err(|e| e.to_string())?;
                buffer.SetCurrentLength(len).map_err(|e| e.to_string())?;

                let sample = MFCreateSample().map_err(|e| e.to_string())?;
                sample.AddBuffer(&buffer).map_err(|e| e.to_string())?;
                sample
                    .SetSampleTime(hns(first))
                    .map_err(|e| e.to_string())?;
                sample
                    .SetSampleDuration(hns(first + count) - hns(first))
                    .map_err(|e| e.to_string())?;
                self.writer
                    .WriteSample(stream, &sample)
                    .map_err(|e| format!("encode audio: {e}"))?;
            }
            Ok(())
        }

        /// Encode interleaved 16-bit stereo samples (48 kHz) starting at output sample frame
        /// `start`. Coalesces small 60 fps chunks (~800 frames) into ~4096-frame batches to cut
        /// per-frame COM/AAC submission overhead. A no-op when the file has no soundtrack.
        pub fn write_audio(&self, samples: &[i16], start: u64) -> Result<(), String> {
            if self.audio.is_none() || samples.is_empty() {
                return Ok(());
            }
            const BATCH_SAMPLES: usize = 4096 * 2; // 4096 stereo frames (~85 ms)
            let mut pending = self.audio_pending.borrow_mut();
            let contiguous =
                pending.1.is_empty() || pending.0 + (pending.1.len() / 2) as u64 == start;
            if !contiguous {
                let (p_start, p_buf) = (pending.0, std::mem::take(&mut pending.1));
                drop(pending);
                self.flush_audio_samples(&p_buf, p_start)?;
                pending = self.audio_pending.borrow_mut();
            }
            if pending.1.is_empty() {
                pending.0 = start;
            }
            pending.1.extend_from_slice(samples);
            if pending.1.len() >= BATCH_SAMPLES {
                let (p_start, p_buf) = (pending.0, std::mem::take(&mut pending.1));
                drop(pending);
                self.flush_audio_samples(&p_buf, p_start)?;
            }
            Ok(())
        }

        /// Flush any coalesced soundtrack samples before finalizing.
        pub fn end_audio(&self) {
            let (p_start, p_buf) = {
                let mut pending = self.audio_pending.borrow_mut();
                (pending.0, std::mem::take(&mut pending.1))
            };
            if !p_buf.is_empty() {
                let _ = self.flush_audio_samples(&p_buf, p_start);
            }
        }

        /// Abort an in-progress export cleanly without finalizing the container.
        pub fn cancel(self) {
            drop(self);
        }

        /// Flush the encoder, finalize the MP4 container, and ensure `+faststart` (`moov` before
        /// `mdat`) + explicit BT.709 `colr` (`nclx`) metadata.
        pub fn finish(self) -> Result<(), String> {
            self.end_audio();
            let path = self.path.clone();
            // SAFETY: finalizing a writer we began writing on.
            let res = unsafe { self.writer.Finalize().map_err(|e| e.to_string()) };
            // Drop writer (closing file handle) before ISO BMFF post-pass.
            drop(self);
            res?;
            if let Err(e) = finalize_mp4_faststart_and_colr(&path) {
                tracing::warn!("MP4 faststart/colr post-pass skipped: {e}");
            }
            Ok(())
        }
    }
}

#[cfg(windows)]
pub use imp::Mp4Encoder;

#[cfg(target_os = "macos")]
#[path = "macos/mp4.rs"]
mod mac;
#[cfg(target_os = "macos")]
pub use mac::Mp4Encoder;

/// Stub for other targets (keeps `cargo check` portable).
#[cfg(not(any(windows, target_os = "macos")))]
pub struct Mp4Encoder;

#[cfg(not(any(windows, target_os = "macos")))]
impl Mp4Encoder {
    pub fn new(
        _path: &std::path::Path,
        _w: u32,
        _h: u32,
        _fps: u32,
        _quality: u8,
        _audio: bool,
    ) -> Result<Self, String> {
        Err("MP4 export is Windows/macOS-only".into())
    }
    pub fn new_software(
        _path: &std::path::Path,
        _w: u32,
        _h: u32,
        _fps: u32,
        _quality: u8,
        _audio: bool,
    ) -> Result<Self, String> {
        Err("MP4 export is Windows/macOS-only".into())
    }
    pub fn is_hardware(&self) -> bool {
        false
    }
    pub fn has_audio(&self) -> bool {
        false
    }
    pub fn end_audio(&self) {}
    pub fn write_audio(&self, _samples: &[i16], _start: u64) -> Result<(), String> {
        Err("MP4 export is Windows/macOS-only".into())
    }
    pub fn write_rgba(&self, _rgba: &[u8], _i: u32) -> Result<(), String> {
        Err("MP4 export is Windows/macOS-only".into())
    }
    pub fn write_bgra(&self, _bgra: &[u8], _i: u32) -> Result<(), String> {
        Err("MP4 export is Windows/macOS-only".into())
    }
    pub fn write_repeat(&self, _i: u32) -> Result<(), String> {
        Err("MP4 export is Windows/macOS-only".into())
    }
    pub fn cancel(self) {}
    pub fn finish(self) -> Result<(), String> {
        Err("MP4 export is Windows/macOS-only".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Convert a `w`x`h` frame filled with one color and return (Y, Cb, Cr) of its pixels.
    fn solid(w: usize, h: usize, rgb: [u8; 3]) -> (u8, u8, u8) {
        let rgba: Vec<u8> = (0..w * h)
            .flat_map(|_| [rgb[0], rgb[1], rgb[2], 255])
            .collect();
        let mut y = vec![0u8; w * h];
        let mut uv = vec![0u8; w * h / 2];
        rgba_to_nv12(&rgba, w, &mut y, &mut uv);
        assert!(y.iter().all(|&v| v == y[0]), "luma is flat");
        let (pairs, _) = uv.as_chunks::<2>();
        assert!(pairs.iter().all(|p| *p == pairs[0]), "chroma is flat");
        (y[0], uv[0], uv[1])
    }

    #[test]
    fn nv12_is_bt709_studio_range() {
        // The reference points of BT.709 in 8-bit studio range.
        assert_eq!(solid(4, 2, [0, 0, 0]), (16, 128, 128));
        assert_eq!(solid(4, 2, [255, 255, 255]), (235, 128, 128));
        assert_eq!(solid(6, 4, [255, 0, 0]), (63, 102, 240));
        assert_eq!(solid(6, 4, [0, 0, 255]), (32, 240, 118));
        // Grays carry no color.
        assert_eq!(solid(2, 2, [128, 128, 128]), (126, 128, 128));
    }

    #[test]
    fn nv12_chroma_averages_each_2x2_block() {
        // One 2x2 block: a red, a blue and two black pixels.
        let rgba = [
            255, 0, 0, 255, 0, 0, 255, 255, // top row
            0, 0, 0, 255, 0, 0, 0, 255, // bottom row
        ];
        let (mut y, mut uv) = ([0u8; 4], [0u8; 2]);
        rgba_to_nv12(&rgba, 2, &mut y, &mut uv);
        // Luma stays per pixel...
        assert_eq!(y, [63, 32, 16, 16]);
        // ...chroma is the block's average color (a dark magenta), not any one pixel's.
        assert!(uv[0] > 128 && uv[1] > 128, "{uv:?}");
        assert!(uv[0] < 240 && uv[1] < 240, "{uv:?}");
    }

    #[test]
    fn bitrate_follows_size_rate_and_quality() {
        let low = bitrate(1920, 1080, 30, 40);
        let high = bitrate(1920, 1080, 30, 100);
        assert!(high > low * 4);
        assert!(bitrate(1920, 1080, 60, 100) > high);
        // Clamped at both ends.
        assert_eq!(bitrate(64, 64, 8, 40), 1_500_000);
        assert_eq!(bitrate(7680, 4320, 60, 100), MAX_BITRATE);
        // 4K at 60 fps stays within H.264 Level 5.1/5.2 hardware budgets.
        assert!(bitrate(3840, 2160, 60, 100) >= 45_000_000);
        assert!(bitrate(3840, 2160, 60, 100) <= MAX_BITRATE);
    }

    #[test]
    fn bgra_and_simd_match_scalar_nv12_bit_exact() {
        let (w, h) = (38usize, 6usize); // exercises AVX2 8-px loop + scalar tail (38 = 4*8 + 6)
        let mut rgba = Vec::with_capacity(w * h * 4);
        let mut bgra = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                let r = ((x * 7 + y * 31) % 256) as u8;
                let g = ((x * 13 + y * 59) % 256) as u8;
                let b = ((x * 29 + y * 17) % 256) as u8;
                rgba.extend_from_slice(&[r, g, b, 255]);
                bgra.extend_from_slice(&[b, g, r, 255]);
            }
        }
        let mut y_ref = vec![0u8; w * h];
        let mut uv_ref = vec![0u8; w * h / 2];
        for row_pair in 0..(h / 2) {
            nv12_row_pair_scalar::<false>(
                &rgba[row_pair * w * 8..(row_pair + 1) * w * 8],
                w,
                &mut y_ref[row_pair * w * 2..(row_pair + 1) * w * 2],
                &mut uv_ref[row_pair * w..(row_pair + 1) * w],
            );
        }
        let mut y_rgba = vec![0u8; w * h];
        let mut uv_rgba = vec![0u8; w * h / 2];
        rgba_to_nv12(&rgba, w, &mut y_rgba, &mut uv_rgba);
        assert_eq!(y_rgba, y_ref);
        assert_eq!(uv_rgba, uv_ref);

        let mut y_bgra = vec![0u8; w * h];
        let mut uv_bgra = vec![0u8; w * h / 2];
        bgra_to_nv12(&bgra, w, &mut y_bgra, &mut uv_bgra);
        assert_eq!(y_bgra, y_ref);
        assert_eq!(uv_bgra, uv_ref);
    }

    #[test]
    fn faststart_relocates_moov_injects_colr_and_patches_stco() {
        fn make_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
            let mut out = ((8 + payload.len()) as u32).to_be_bytes().to_vec();
            out.extend_from_slice(kind);
            out.extend_from_slice(payload);
            out
        }
        let ftyp = make_box(b"ftyp", b"isom\0\0\0\0");
        let mdat = make_box(b"mdat", &[0xAA; 64]);
        let orig_chunk_off = (ftyp.len() + 8) as u32;
        let mut stco_payload = vec![0u8; 8]; // version/flags + count=1
        stco_payload[4..8].copy_from_slice(&1u32.to_be_bytes());
        stco_payload.extend_from_slice(&orig_chunk_off.to_be_bytes());
        let stco = make_box(b"stco", &stco_payload);

        let avc1_payload = vec![0u8; 78]; // minimal VisualSampleEntry without colr
        let avc1 = make_box(b"avc1", &avc1_payload);
        let mut stsd_payload = vec![0u8; 8];
        stsd_payload[4..8].copy_from_slice(&1u32.to_be_bytes());
        stsd_payload.extend_from_slice(&avc1);
        let stsd = make_box(b"stsd", &stsd_payload);

        let mut stbl_payload = Vec::new();
        stbl_payload.extend_from_slice(&stsd);
        stbl_payload.extend_from_slice(&stco);
        let stbl = make_box(b"stbl", &stbl_payload);
        let minf = make_box(b"minf", &stbl);
        let mdia = make_box(b"mdia", &minf);
        let trak = make_box(b"trak", &mdia);
        let moov = make_box(b"moov", &trak);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tail-moov.mp4");
        let mut raw = Vec::new();
        raw.extend_from_slice(&ftyp);
        raw.extend_from_slice(&mdat);
        raw.extend_from_slice(&moov);
        std::fs::write(&path, &raw).unwrap();

        finalize_mp4_faststart_and_colr(&path).unwrap();
        let after = std::fs::read(&path).unwrap();
        // Order is now ftyp -> moov -> mdat, and moov grew by 19 bytes (COLR_BT709_BOX).
        let (sz0, k0) = read_box_32(&after, 0).unwrap();
        assert_eq!(&k0, b"ftyp");
        let (sz1, k1) = read_box_32(&after, sz0).unwrap();
        assert_eq!(&k1, b"moov");
        assert_eq!(sz1, moov.len() + COLR_BT709_BOX.len());
        let (_, k2) = read_box_32(&after, sz0 + sz1).unwrap();
        assert_eq!(&k2, b"mdat");
        // Verify COLR_BT709_BOX is inside moov and stco was shifted by +sz1.
        assert!(after[sz0..sz0 + sz1]
            .windows(COLR_BT709_BOX.len())
            .any(|w| w == COLR_BT709_BOX));
        let stco_pos = after[sz0..sz0 + sz1]
            .windows(4)
            .position(|w| w == b"stco")
            .unwrap()
            + sz0;
        let patched_off = u32::from_be_bytes([
            after[stco_pos + 12],
            after[stco_pos + 13],
            after[stco_pos + 14],
            after[stco_pos + 15],
        ]);
        assert_eq!(patched_off, orig_chunk_off + sz1 as u32);
    }

    /// One 4K export through the real compositor and encoder, printing what each stage costs.
    /// Writes the file to `VUOOM_PERF_OUT` for the workflow to inspect.
    #[cfg(any(windows, target_os = "macos"))]
    fn bench_export(name: &str, padding: f64, out: &std::path::Path) -> (u32, u32) {
        use std::time::{Duration, Instant};
        use vuoom_project::{Project, SourceInfo};
        use vuoom_render::{build_scene, BgFill, Compositor};
        use vuoom_zoom::{simulate, ZoomConfig};
        const FPS: u32 = 30;
        const FRAMES: u32 = 45;
        let (sw, sh) = (3840u32, 2160u32);
        let Some(compositor) = Compositor::new() else {
            panic!("no GPU adapter on this machine");
        };
        println!("PERF adapter: {}", compositor.adapter());
        let mut project = Project::new(SourceInfo {
            path: String::new(),
            width: sw,
            height: sh,
            fps: f64::from(FPS),
            duration: f64::from(FRAMES) / f64::from(FPS),
        });
        project.frame.padding = padding;
        let cfg = ZoomConfig::default();
        let duration = project.source.duration;
        let track = simulate(&[], &[], duration, f64::from(FPS), &cfg);
        let (w, h) = project.output_dims();
        let (w, h) = fit_h264(w + w % 2, h + h % 2);
        let mut source = vec![255u8; (sw * sh * 4) as usize];
        for (i, p) in source.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            p[0] = (i % 251) as u8;
            p[1] = (i / 3840 % 256) as u8;
        }
        let bg = BgFill::solid([0.1, 0.1, 0.12, 1.0]);
        let encoder = Mp4Encoder::new(out, w, h, FPS, 85, false).expect("MP4 encoder");
        let mut encoded = Duration::ZERO;
        let mut idx = 0u32;
        let start = Instant::now();
        {
            let mut stream = compositor.begin_export_stream();
            let mut emit = |rgba: Vec<u8>| -> Result<(), String> {
                let at = Instant::now();
                encoder.write_rgba(&rgba, idx)?;
                encoded += at.elapsed();
                compositor.recycle(rgba);
                idx += 1;
                Ok(())
            };
            for i in 0..FRAMES {
                // A bar that moves, so each frame has something new to encode.
                let row = (i * 40) as usize * sw as usize * 4;
                source[row..row + sw as usize * 40].fill(i as u8 * 5);
                let t = f64::from(i) / f64::from(FPS);
                let scene = build_scene(&project, &track, w, h, t);
                stream
                    .push(&source, None, sw, sh, w, h, &scene, bg, None, &mut emit)
                    .expect("composite");
            }
            stream.finish(&mut emit).expect("flush");
        }
        assert_eq!(idx, FRAMES);
        let drawn = start.elapsed().saturating_sub(encoded);
        encoder.finish().expect("finish");
        let total = start.elapsed().as_secs_f64();
        println!(
            "PERF export {name} {w}x{h}: {:.1} fps, composite {:.0} ms, encode {:.0} ms a frame",
            f64::from(FRAMES) / total,
            drawn.as_secs_f64() * 1000.0 / f64::from(FRAMES),
            encoded.as_secs_f64() * 1000.0 / f64::from(FRAMES),
        );
        assert!(std::fs::metadata(out).is_ok_and(|m| m.len() > 1000));
        (w, h)
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    #[ignore = "a 4K benchmark, run by the engine-4k workflow"]
    fn perf_4k_export() {
        let dir = std::env::var_os("VUOOM_PERF_OUT").map_or_else(std::env::temp_dir, Into::into);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(
            bench_export("plain", 0.0, &dir.join("plain.mp4")),
            (3840, 2160)
        );
        let (w, h) = bench_export("framed", 0.08, &dir.join("framed.mp4"));
        assert!(w <= 4096 && h <= 2304, "{w}x{h}");
    }

    #[test]
    fn frames_that_fit_h264_are_left_alone() {
        assert_eq!(fit_h264(1920, 1080), (1920, 1080));
        assert_eq!(fit_h264(3840, 2160), (3840, 2160));
        assert_eq!(fit_h264(4096, 2304), (4096, 2304));
    }

    #[test]
    fn a_framed_4k_take_shrinks_to_what_h264_holds() {
        let (w, h) = fit_h264(4454, 2506);
        assert!(w <= 4096 && h <= 4096, "{w}x{h}");
        assert!(u64::from(w) * u64::from(h) <= 4096 * 2304, "{w}x{h}");
        assert!(w % 2 == 0 && h % 2 == 0, "{w}x{h}");
        let (was, now) = (4454.0 / 2506.0, f64::from(w) / f64::from(h));
        assert!((was - now).abs() < 0.01, "shape {was} became {now}");
        // Tall, and an 8K take.
        let (w, h) = fit_h264(2160, 7680);
        assert!(h <= 4096 && w % 2 == 0, "{w}x{h}");
        let (w, h) = fit_h264(7680, 4320);
        assert!(w <= 4096 && h <= 4096, "{w}x{h}");
    }

    /// A real encode through VideoToolbox: two seconds of moving 720p frames with a
    /// soundtrack, then the container is checked for its boxes and both tracks.
    #[cfg(target_os = "macos")]
    #[test]
    fn mac_encodes_an_mp4_with_sound() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("t.mp4");
        let (w, h, fps) = (1280u32, 720u32, 30u32);
        let enc = Mp4Encoder::new(&out, w, h, fps, 85, true).expect("encoder");
        assert!(enc.has_audio());
        // The soundtrack as the export feeds it: AUDIO_LEAD_SECS ahead of the video.
        let total = u64::from(fps * 2) * (48_000 / u64::from(fps));
        let mut audio_done = 0u64;
        let mut frame = vec![0u8; (w * h * 4) as usize];
        let per_frame = 48_000 / fps as usize;
        for i in 0..(fps * 2) {
            for (k, p) in frame.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let x = (k as u32 % w + i * 8) as u8;
                *p = [x, (k as u32 / w) as u8, 128, 255];
            }
            enc.write_rgba(&frame, i)
                .unwrap_or_else(|e| panic!("frame {i}: {e}"));
            let start = u64::from(i) * per_frame as u64;
            let lead = (AUDIO_LEAD_SECS * 48_000.0) as u64;
            let until = (start + per_frame as u64 + lead).min(total);
            if until > audio_done {
                let tone: Vec<i16> = (audio_done..until)
                    .flat_map(|n| {
                        let v = ((n as f64 / 48_000.0 * 440.0 * std::f64::consts::TAU).sin()
                            * 8000.0) as i16;
                        [v, v]
                    })
                    .collect();
                enc.write_audio(&tone, audio_done).expect("audio");
                audio_done = until;
                if audio_done == total {
                    enc.end_audio();
                }
            }
        }
        enc.finish().expect("finish");
        if let Some(keep) = std::env::var_os("VUOOM_MP4_OUT") {
            std::fs::copy(&out, keep).unwrap();
        }
        let bytes = std::fs::read(&out).unwrap();
        assert!(bytes.len() > 20_000, "{} bytes", bytes.len());
        let has = |tag: &[u8]| bytes.windows(4).any(|w| w == tag);
        assert!(has(b"ftyp") && has(b"moov") && has(b"mdat"));
        assert!(has(b"avc1"), "no H.264 track");
        assert!(has(b"mp4a"), "no AAC track");
    }
}
