//! GIF and animated WebP export.
//!
//! Composited RGBA frames are downscaled and frame-selected to the target fps, then encoded
//! by either the pure-Rust `native` GIF encoder (`gif` + `color_quant`) or Google `libwebp`
//! (`webp`) into compact animated WebP files, streamed frame-by-frame to bound memory. This
//! keeps Vuoom's own code Apache-2.0 (nothing AGPL is linked). Size is estimated by
//! sample-and-extrapolate. See `docs/06-Export.md`.

mod error;
mod image;
mod native;
mod plan;
mod settings;
mod webp;

pub use error::EncodeError;
pub use image::{
    decode_png, encode_png_fast_to_vec, encode_png_to_vec, read_png, rgba_bytes, swizzle_rb,
    write_png, RgbaImage,
};
pub use native::{
    downscale_rgba, estimate_gif_native_bytes, estimate_gif_native_window_and_key,
    export_gif_native, export_gif_native_streaming, export_gif_stream_dedup,
    export_gif_stream_dedup_with_recycle, frame_delay_cs, quality_to_speed,
};
pub use plan::{estimate_delta_total_bytes, estimate_total_bytes, plan_frames, EmittedFrame};
pub use settings::{GifSettings, WebpSettings};
pub use webp::{
    encode_webp_to_vec, estimate_webp_bytes_fast, export_webp, export_webp_stream_dedup,
    export_webp_stream_dedup_with_recycle, export_webp_streaming,
};

/// Frame input for streaming exporters; [`StreamFrame::Repeat`] signals that the frame is
/// visually identical to the previous frame and extends its hold time without re-encoding.
#[derive(Debug, Clone)]
pub enum StreamFrame {
    Image(RgbaImage),
    Repeat,
}

fn export_threads(cores: usize) -> Option<usize> {
    (cores <= 4).then(|| cores.saturating_sub(1).max(1))
}

/// Share a smaller Rayon pool across exporters on machines with few processors.
pub fn export_work<T: Send>(work: impl FnOnce() -> T + Send) -> T {
    static POOL: std::sync::OnceLock<Option<rayon::ThreadPool>> = std::sync::OnceLock::new();
    match POOL.get_or_init(|| {
        let cores = std::thread::available_parallelism().ok()?.get();
        rayon::ThreadPoolBuilder::new()
            .num_threads(export_threads(cores)?)
            .thread_name(|i| format!("vuoom-export-{i}"))
            .build()
            .ok()
    }) {
        Some(pool) => pool.install(work),
        None => work(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_exports_reserve_one_processor_when_possible() {
        assert_eq!(export_threads(1), Some(1));
        assert_eq!(export_threads(2), Some(1));
        assert_eq!(export_threads(4), Some(3));
        assert_eq!(export_threads(5), None);
    }
}
