//! RGBA frame container + PNG writer (the format gifski consumes).

use crate::error::EncodeError;
use std::fs::File;
use std::io::{BufReader, BufWriter};
use std::path::Path;

/// Allow 8K in either orientation, with a 256 MiB ceiling per decoded frame.
#[must_use]
pub fn rgba_bytes(w: u32, h: u32) -> Option<usize> {
    if !(1..=16_384).contains(&w) || !(1..=16_384).contains(&h) {
        return None;
    }
    let bytes = w as usize * h as usize * 4;
    (bytes <= 256 << 20).then_some(bytes)
}

/// An 8-bit RGBA image: `pixels.len() == width * height * 4`.
#[derive(Debug, Clone)]
pub struct RgbaImage {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl RgbaImage {
    #[must_use]
    pub fn new(width: u32, height: u32, pixels: Vec<u8>) -> Self {
        Self {
            width,
            height,
            pixels,
        }
    }

    /// Whether the pixel buffer length matches `width * height * 4`.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        (self.width as usize)
            .checked_mul(self.height as usize)
            .and_then(|n| n.checked_mul(4))
            == Some(self.pixels.len())
    }
}

/// Write an [`RgbaImage`] to `path` as a PNG.
///
/// # Errors
/// Returns [`EncodeError`] on I/O failure or if the pixel buffer is the wrong size.
pub fn write_png(path: &Path, img: &RgbaImage) -> Result<(), EncodeError> {
    encode_png(
        BufWriter::new(File::create(path)?),
        img,
        png::Compression::default(),
    )
}

/// Encode an [`RgbaImage`] to an in-memory PNG (e.g. for a data-URL screenshot).
///
/// # Errors
/// Returns [`EncodeError`] if the pixel buffer is the wrong size or encoding fails.
pub fn encode_png_to_vec(img: &RgbaImage) -> Result<Vec<u8>, EncodeError> {
    let mut out = Vec::new();
    encode_png(&mut out, img, png::Compression::default())?;
    Ok(out)
}

/// Encode to PNG bytes as fast as the format allows, for a full 4K frame someone is waiting
/// on: a few times larger than [`encode_png_to_vec`], and a small fraction of the time.
///
/// # Errors
/// Returns an [`EncodeError`] if encoding fails.
pub fn encode_png_fast_to_vec(img: &RgbaImage) -> Result<Vec<u8>, EncodeError> {
    let mut out = Vec::new();
    encode_png(&mut out, img, png::Compression::Fast)?;
    Ok(out)
}

/// Shared PNG encode into any writer.
fn encode_png<W: std::io::Write>(
    w: W,
    img: &RgbaImage,
    compression: png::Compression,
) -> Result<(), EncodeError> {
    if !img.is_valid() {
        return Err(EncodeError::Png(format!(
            "pixel buffer {} != {}x{}x4",
            img.pixels.len(),
            img.width,
            img.height
        )));
    }
    let mut encoder = png::Encoder::new(w, img.width, img.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(compression);
    let mut writer = encoder
        .write_header()
        .map_err(|e| EncodeError::Png(e.to_string()))?;
    writer
        .write_image_data(&img.pixels)
        .map_err(|e| EncodeError::Png(e.to_string()))?;
    writer.finish().map_err(|e| EncodeError::Png(e.to_string()))
}

/// Read an RGBA8 PNG written by [`write_png`] back into an [`RgbaImage`].
///
/// # Errors
/// Returns [`EncodeError`] on I/O failure or an unsupported (non-8-bit / exotic) PNG.
pub fn read_png(path: &Path) -> Result<RgbaImage, EncodeError> {
    let file = File::open(path)?;
    let decoder = png::Decoder::new(BufReader::new(file));
    let mut reader = decoder
        .read_info()
        .map_err(|e| EncodeError::Png(e.to_string()))?;
    let damaged = || EncodeError::Png("This project's recording is damaged.".into());
    let (w, h) = reader.info().size();
    let rgba = rgba_bytes(w, h).ok_or_else(damaged)?;
    let buf_size = reader
        .output_buffer_size()
        .filter(|&n| n <= rgba)
        .ok_or_else(damaged)?;
    let mut buf = Vec::new();
    buf.try_reserve_exact(buf_size).map_err(|_| damaged())?;
    buf.resize(buf_size, 0);
    let info = reader
        .next_frame(&mut buf)
        .map_err(|e| EncodeError::Png(e.to_string()))?;
    buf.truncate(info.buffer_size());
    if info.bit_depth != png::BitDepth::Eight {
        return Err(EncodeError::Png(format!(
            "unsupported PNG bit depth {:?}",
            info.bit_depth
        )));
    }
    let pixels = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::Rgb => {
            let mut out = Vec::new();
            out.try_reserve_exact(rgba).map_err(|_| damaged())?;
            for px in buf.as_chunks::<3>().0 {
                out.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
            out
        }
        other => {
            return Err(EncodeError::Png(format!(
                "unsupported PNG color type {other:?}"
            )))
        }
    };
    Ok(RgbaImage::new(info.width, info.height, pixels))
}

/// Decode a PNG picture of any kind (palette, gray, 16 bits) to RGBA.
///
/// # Errors
/// Returns [`EncodeError`] if the bytes aren't a PNG or the picture is too large.
pub fn decode_png(bytes: &[u8]) -> Result<RgbaImage, EncodeError> {
    let bad = |e: png::DecodingError| EncodeError::Png(e.to_string());
    let too_large = || EncodeError::Png("That picture is too large.".into());
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(
        png::Transformations::normalize_to_color8() | png::Transformations::ALPHA,
    );
    let mut reader = decoder.read_info().map_err(bad)?;
    let (w, h) = reader.info().size();
    let rgba = rgba_bytes(w, h).ok_or_else(too_large)?;
    let size = reader
        .output_buffer_size()
        .filter(|&n| n <= rgba)
        .ok_or_else(too_large)?;
    let mut buf = Vec::new();
    buf.try_reserve_exact(size).map_err(|_| too_large())?;
    buf.resize(size, 0);
    let info = reader.next_frame(&mut buf).map_err(bad)?;
    buf.truncate(info.buffer_size());
    let pixels = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::GrayscaleAlpha => buf
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|&[g, a]| [g, g, g, a])
            .collect(),
        other => {
            return Err(EncodeError::Png(format!(
                "unsupported PNG color type {other:?}"
            )))
        }
    };
    Ok(RgbaImage::new(info.width, info.height, pixels))
}

/// Swap the red and blue channels of a 4-byte-per-pixel buffer (BGRA↔RGBA, the op is its
/// own inverse). Panics-free: a trailing partial pixel is left untouched.
#[must_use]
pub fn swizzle_rb(src: &[u8]) -> Vec<u8> {
    let mut out = src.to_vec();
    for px in out.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_size_budget_allows_8k_but_refuses_oversized_frames() {
        assert_eq!(rgba_bytes(7680, 4320), Some(132_710_400));
        assert_eq!(rgba_bytes(16384, 16384), None);
        assert_eq!(rgba_bytes(u32::MAX, 1), None);
        assert!(!RgbaImage::new(u32::MAX, u32::MAX, vec![]).is_valid());
    }

    #[test]
    fn pictures_decode_from_every_kind_of_png() {
        let encoded = |color, depth, data: &[u8]| {
            let mut out = Vec::new();
            let mut encoder = png::Encoder::new(&mut out, 1, 1);
            encoder.set_color(color);
            encoder.set_depth(depth);
            if color == png::ColorType::Indexed {
                encoder.set_palette(vec![10, 20, 30]);
                encoder.set_trns(vec![40]);
            }
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(data).unwrap();
            writer.finish().unwrap();
            decode_png(&out).unwrap().pixels
        };
        use png::{BitDepth::*, ColorType::*};
        assert_eq!(encoded(Rgba, Eight, &[1, 2, 3, 4]), [1, 2, 3, 4]);
        assert_eq!(encoded(Rgb, Eight, &[1, 2, 3]), [1, 2, 3, 255]);
        assert_eq!(encoded(Grayscale, Eight, &[9]), [9, 9, 9, 255]);
        assert_eq!(encoded(GrayscaleAlpha, Eight, &[9, 8]), [9, 9, 9, 8]);
        assert_eq!(encoded(Indexed, Eight, &[0]), [10, 20, 30, 40]);
        assert_eq!(encoded(Rgb, Sixteen, &[1, 0, 2, 0, 3, 0]), [1, 2, 3, 255]);
        assert!(decode_png(b"not a png").is_err());
    }

    #[test]
    fn valid_buffer_check() {
        assert!(RgbaImage::new(2, 2, vec![0u8; 16]).is_valid());
        assert!(!RgbaImage::new(2, 2, vec![0u8; 15]).is_valid());
    }

    #[test]
    fn writes_valid_png_signature() {
        let img = RgbaImage::new(2, 2, vec![255u8; 16]);
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.png");
        write_png(&p, &img).unwrap();
        let bytes = std::fs::read(&p).unwrap();
        assert_eq!(
            &bytes[0..8],
            &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]
        );
    }

    #[test]
    fn wrong_size_buffer_errors() {
        let img = RgbaImage::new(2, 2, vec![0u8; 10]);
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("bad.png");
        assert!(matches!(write_png(&p, &img), Err(EncodeError::Png(_))));
    }

    #[test]
    fn final_png_flush_is_checked() {
        struct Full;
        impl std::io::Write for Full {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::Error::other("full"))
            }
        }
        let img = RgbaImage::new(1, 1, vec![255; 4]);
        assert!(encode_png(Full, &img, png::Compression::Fast).is_err());
    }

    #[test]
    fn png_round_trips_rgba() {
        let img = RgbaImage::new(2, 1, vec![1, 2, 3, 255, 4, 5, 6, 255]);
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("rt.png");
        write_png(&p, &img).unwrap();
        let back = read_png(&p).unwrap();
        assert_eq!((back.width, back.height), (2, 1));
        assert_eq!(back.pixels, img.pixels);
    }

    #[test]
    fn swizzle_is_its_own_inverse() {
        let bgra = vec![10, 20, 30, 255];
        let rgba = swizzle_rb(&bgra);
        assert_eq!(rgba, vec![30, 20, 10, 255]);
        assert_eq!(swizzle_rb(&rgba), bgra);
    }
}
