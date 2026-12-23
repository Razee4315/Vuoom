//! The Vuoom compositor.
//!
//! Today: the pure, GPU-free [`layout`] math (per-frame source crop + destination rect +
//! corner radius) that the wgpu pipeline will consume. Next: a single `wgpu::Device` on
//! the DX12 backend rendering background → source(zoom/pan) → rounded-corner SDF + shadow
//! → cursor → text (glyphon) + annotations (lyon) into an offscreen RGBA texture, shared
//! by the preview and GIF-export sinks. See `docs/05-Compositing-and-Preview.md`.

mod compositor;
pub mod cursor;
mod layout;
mod scene;
mod shapes;

pub use compositor::{is_plain_1to1, BgFill, CameraImage, Compositor, ExportStream, RenderQuality};

pub use cursor::DragIndex;
pub use layout::{
    camera_src_rect, compute_layout, content_rect, CompositeLayout, NormRect, PxRect, PxShadow,
};
pub use scene::{
    build_scene, build_scene_with_fps, build_scene_with_options, mask_view, shutter_dt, MaskView,
    ResolvedArrow, ResolvedCamera, ResolvedCaption, ResolvedCursor, ResolvedHighlight,
    ResolvedText, Scene, SceneOptions, BLUR_EXPOSURE,
};
