//! JPEG through the Windows Imaging Component on Windows (built in, nothing to bundle,
//! quick at webcam sizes) and in pure Rust elsewhere. Pixels are BGRA with opaque alpha on
//! both sides.

#[derive(Clone, Copy)]
struct Limits {
    side: usize,
    pixels: usize,
}

const PICTURE: Limits = Limits {
    side: 16_384,
    pixels: 8192 * 8192,
};
const CAMERA: Limits = Limits {
    side: 4096,
    pixels: 4096 * 2160,
};

impl Limits {
    fn bytes(self, w: usize, h: usize) -> Option<usize> {
        if w == 0 || h == 0 || w.max(h) > self.side {
            return None;
        }
        let pixels = w.checked_mul(h)?;
        if pixels > self.pixels {
            return None;
        }
        pixels.checked_mul(4)
    }
}

#[cfg(windows)]
mod imp {
    use std::cell::RefCell;
    use windows::core::{Error, Result, PWSTR};
    use windows::Win32::Foundation::{E_FAIL, HGLOBAL};
    use windows::Win32::Graphics::Imaging::{
        CLSID_WICImagingFactory, GUID_ContainerFormatJpeg, GUID_WICPixelFormat24bppBGR,
        GUID_WICPixelFormat32bppBGRA, IWICImagingFactory, WICBitmapEncoderNoCache,
        WICConvertBitmapSource, WICDecodeMetadataCacheOnDemand,
    };
    use windows::Win32::System::Com::StructuredStorage::{CreateStreamOnHGlobal, PROPBAG2};
    use windows::Win32::System::Com::{
        CoCreateInstance, CLSCTX_INPROC_SERVER, STREAM_SEEK_END, STREAM_SEEK_SET,
    };
    use windows::Win32::System::Variant::VARIANT;

    /// Target WIC JPEG quality (0.0..=1.0). Matches macOS `jpeg-encoder` (88) for crisp
    /// webcam frames without visible 8x8 DCT blocking.
    const JPEG_QUALITY: f32 = 0.88;

    thread_local! {
        /// One imaging factory per thread (COM objects here aren't shared across threads).
        static FACTORY: RefCell<Option<IWICImagingFactory>> = const { RefCell::new(None) };
        /// Reusable packed-BGR conversion buffer so 30 fps capture avoids per-frame allocs.
        static BGR_SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    }

    fn with_factory<T>(f: impl FnOnce(&IWICImagingFactory) -> Result<T>) -> Result<T> {
        FACTORY.with(|cell| {
            let mut slot = cell.borrow_mut();
            if slot.is_none() {
                // Left initialized for the thread's life on purpose: the balancing call would run
                // from the thread's exit cleanup, under the loader lock, where COM may deadlock.
                std::mem::forget(crate::com());
                // SAFETY: create the in-process imaging factory in this apartment.
                *slot = Some(unsafe {
                    CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?
                });
            }
            let factory = slot.as_ref().ok_or_else(|| Error::from(E_FAIL))?;
            f(factory)
        })
    }

    pub fn encode(bgra: &[u8], w: u32, h: u32) -> std::result::Result<Vec<u8>, String> {
        encode_com(bgra, w, h).map_err(|e| format!("jpeg encode: {e}"))
    }

    pub fn decode(
        jpeg: &[u8],
        limits: super::Limits,
    ) -> std::result::Result<(u32, u32, Vec<u8>), String> {
        decode_com(jpeg, limits).map_err(|e| format!("jpeg decode: {e}"))
    }

    fn encode_com(bgra: &[u8], w: u32, h: u32) -> Result<Vec<u8>> {
        BGR_SCRATCH.with(|cell| {
            let mut bgr = cell.borrow_mut();
            let px_count = w as usize * h as usize;
            bgr.clear();
            bgr.reserve(px_count * 3);
            for p in bgra.as_chunks::<4>().0.iter().take(px_count) {
                bgr.extend_from_slice(&[p[0], p[1], p[2]]);
            }
            with_factory(|f| {
                // SAFETY: WIC calls on live interfaces; `bgr` holds exactly `h` rows of `w * 3`
                // bytes, `name` outlives `bag.Write`, and the stream is read back only up to
                // its own length.
                unsafe {
                    let stream = CreateStreamOnHGlobal(HGLOBAL::default(), true)?;
                    let container = &GUID_ContainerFormatJpeg;
                    let encoder = f.CreateEncoder(container, std::ptr::null())?;
                    encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
                    let mut frame = None;
                    let mut options = None;
                    encoder.CreateNewFrame(&mut frame, &mut options)?;
                    let frame = frame.ok_or_else(|| Error::from(E_FAIL))?;
                    if let Some(bag) = options.as_ref() {
                        let mut name: [u16; 13] = [
                            u16::from(b'I'),
                            u16::from(b'm'),
                            u16::from(b'a'),
                            u16::from(b'g'),
                            u16::from(b'e'),
                            u16::from(b'Q'),
                            u16::from(b'u'),
                            u16::from(b'a'),
                            u16::from(b'l'),
                            u16::from(b'i'),
                            u16::from(b't'),
                            u16::from(b'y'),
                            0,
                        ];
                        let prop = PROPBAG2 {
                            pstrName: PWSTR(name.as_mut_ptr()),
                            ..Default::default()
                        };
                        let val = VARIANT::from(JPEG_QUALITY);
                        let _ = bag.Write(1, &prop, &val);
                    }
                    frame.Initialize(options.as_ref())?;
                    frame.SetSize(w, h)?;
                    let mut format = GUID_WICPixelFormat24bppBGR;
                    frame.SetPixelFormat(&mut format)?;
                    if format != GUID_WICPixelFormat24bppBGR {
                        return Err(Error::from(E_FAIL));
                    }
                    frame.WritePixels(h, w * 3, &bgr)?;
                    frame.Commit()?;
                    encoder.Commit()?;
                    let mut size = 0u64;
                    stream.Seek(0, STREAM_SEEK_END, Some(std::ptr::addr_of_mut!(size)))?;
                    stream.Seek(0, STREAM_SEEK_SET, None)?;
                    let len = u32::try_from(size).map_err(|_| Error::from(E_FAIL))?;
                    let mut out = vec![0u8; len as usize];
                    let mut read = 0u32;
                    let dst = out.as_mut_ptr().cast();
                    let read_ptr = std::ptr::addr_of_mut!(read);
                    stream.Read(dst, len, Some(read_ptr)).ok()?;
                    out.truncate(read as usize);
                    Ok(out)
                }
            })
        })
    }

    fn decode_com(jpeg: &[u8], limits: super::Limits) -> Result<(u32, u32, Vec<u8>)> {
        with_factory(|f| {
            // SAFETY: WIC calls on live interfaces; the stream reads `jpeg`, which outlives
            // it, and `CopyPixels` fills a buffer of exactly `h` rows of `w * 4` bytes.
            unsafe {
                let stream = f.CreateStream()?;
                stream.InitializeFromMemory(jpeg)?;
                let decoder = f.CreateDecoderFromStream(
                    &stream,
                    std::ptr::null(),
                    WICDecodeMetadataCacheOnDemand,
                )?;
                let frame = decoder.GetFrame(0)?;
                let (mut w, mut h) = (0u32, 0u32);
                frame.GetSize(&mut w, &mut h)?;
                let len = limits
                    .bytes(w as usize, h as usize)
                    .ok_or_else(|| Error::from(E_FAIL))?;
                let mut px = Vec::new();
                px.try_reserve_exact(len).map_err(|_| Error::from(E_FAIL))?;
                px.resize(len, 0);
                let bgra = WICConvertBitmapSource(&GUID_WICPixelFormat32bppBGRA, &frame)?;
                bgra.CopyPixels(std::ptr::null(), w * 4, &mut px)?;
                Ok((w, h, px))
            }
        })
    }
}

/// Pure Rust elsewhere: `jpeg-encoder` to write, `zune-jpeg` to read.
#[cfg(not(windows))]
mod imp {
    pub fn encode(bgra: &[u8], w: u32, h: u32) -> Result<Vec<u8>, String> {
        let (Ok(w16), Ok(h16)) = (u16::try_from(w), u16::try_from(h)) else {
            return Err("camera frame too large for JPEG".into());
        };
        let mut out = Vec::with_capacity(bgra.len() / 10);
        let encoder = jpeg_encoder::Encoder::new(&mut out, 88);
        encoder
            .encode(
                &bgra[..w as usize * h as usize * 4],
                w16,
                h16,
                jpeg_encoder::ColorType::Bgra,
            )
            .map_err(|e| format!("jpeg encode: {e}"))?;
        Ok(out)
    }

    pub fn decode(jpeg: &[u8], limits: super::Limits) -> Result<(u32, u32, Vec<u8>), String> {
        use zune_jpeg::zune_core::bytestream::ZCursor;
        use zune_jpeg::zune_core::colorspace::ColorSpace;
        use zune_jpeg::zune_core::options::DecoderOptions;
        let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::BGRA);
        let mut decoder = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(jpeg), options);
        decoder
            .decode_headers()
            .map_err(|e| format!("jpeg decode: {e:?}"))?;
        let (w, h) = decoder
            .dimensions()
            .ok_or_else(|| "jpeg decode: no size".to_string())?;
        let len = limits.bytes(w, h).ok_or("That picture is too large.")?;
        if decoder.output_buffer_size() != Some(len) {
            return Err("jpeg decode: unexpected pixel layout".into());
        }
        let mut px = Vec::new();
        px.try_reserve_exact(len)
            .map_err(|_| "That picture is too large.")?;
        px.resize(len, 0);
        decoder
            .decode_into(&mut px)
            .map_err(|e| format!("jpeg decode: {e:?}"))?;
        Ok((w as u32, h as u32, px))
    }
}

/// Encode a BGRA frame (alpha ignored) as a JPEG.
///
/// # Errors
/// Returns a message if the frame is malformed or the encoder fails.
pub fn encode_bgra(bgra: &[u8], w: u32, h: u32) -> Result<Vec<u8>, String> {
    if w == 0 || h == 0 || bgra.len() < w as usize * h as usize * 4 {
        return Err("camera frame has the wrong size".into());
    }
    imp::encode(bgra, w, h)
}

/// Decode a JPEG to `(width, height, BGRA pixels)`, alpha opaque.
///
/// # Errors
/// Returns a message if the bytes aren't a decodable image.
pub fn decode_bgra(jpeg: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    imp::decode(jpeg, PICTURE)
}

/// Decode a stored camera frame with a tighter limit than a backdrop.
///
/// # Errors
/// Returns a message for an invalid or oversized frame.
pub fn decode_frame_bgra(jpeg: &[u8]) -> Result<(u32, u32, Vec<u8>), String> {
    imp::decode(jpeg, CAMERA)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_pictures_get_the_8k_budget() {
        assert_eq!(PICTURE.bytes(8192, 5464), Some(8192 * 5464 * 4));
        assert_eq!(CAMERA.bytes(7680, 4320), None);
        assert_eq!(CAMERA.bytes(4096, 4096), None);
        assert_eq!(PICTURE.bytes(0, 1), None);
        assert_eq!(PICTURE.bytes(usize::MAX, 2), None);
        assert_eq!(PICTURE.bytes(16_384, 16_384), None);
        let jpeg = encode_bgra(&[255; 64 * 4], 64, 1).unwrap();
        let tiny = Limits {
            side: 64,
            pixels: 63,
        };
        assert!(imp::decode(&jpeg, tiny).is_err());
    }

    #[test]
    fn a_frame_survives_the_round_trip() {
        let (w, h) = (64u32, 48u32);
        let px: Vec<u8> = (0..w * h)
            .flat_map(|i| {
                let (x, y) = (i % w, i / w);
                [(x * 4) as u8, (y * 5) as u8, 128, 255]
            })
            .collect();
        let jpeg = encode_bgra(&px, w, h).unwrap();
        assert_eq!(&jpeg[..2], &[0xFF, 0xD8], "a JPEG starts with SOI");
        assert!(jpeg.len() < px.len());
        let (dw, dh, back) = decode_frame_bgra(&jpeg).unwrap();
        assert_eq!((dw, dh), (w, h));
        let err: u64 = px
            .iter()
            .zip(&back)
            .map(|(a, b)| u64::from(a.abs_diff(*b)))
            .sum();
        let mean = err as f64 / px.len() as f64;
        assert!(mean < 6.0, "mean error {mean}");
        assert!(back.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
    }

    #[test]
    fn garbage_is_an_error_not_a_panic() {
        assert!(decode_bgra(b"definitely not a jpeg").is_err());
        assert!(encode_bgra(&[0; 8], 4, 4).is_err());
    }
}
