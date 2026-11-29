//! Shared Raster Style documents and raster image codecs.

/// Bump when the raster renderer's output for identical inputs can change.
/// Embedded into [`crate::cache::hashing::canonical_render_hash`] so keys
/// generated after an incompatible renderer change never match stale cached bytes.
///
/// v6: async-geotiff 0.13 corrects reprojection, resampling and mask semantics.
pub const RENDERER_VERSION: u32 = 6;

pub mod style;
pub mod types;

#[cfg(feature = "agtiff")]
pub mod agtiff_style;

#[cfg(feature = "raster")]
pub mod convert;
#[cfg(feature = "raster")]
pub mod decode;
#[cfg(feature = "raster")]
pub mod encode;
#[cfg(feature = "raster")]
pub mod image;

pub use types::{ParseResamplingMethodError, ResamplingMethod};

#[cfg(feature = "raster")]
pub use image::RasterImage;
