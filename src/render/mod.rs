//! Server-side raster rendering.
//!
//! The module is split so that **request-shape** code (formats, camera
//! params, static-map URL parsing) compiles unconditionally,
//! while **render execution** (the native MapLibre adapter,
//! image encoding, the renderer pool) is gated behind the `render`
//! cargo feature.
//!
//! Typical adapter flow:
//!
//! 1. Parse the request (path or query params) into a [`RenderRequest`]
//!    via [`RenderRequest::for_tile`] or
//!    [`static_map::build_request`].
//! 2. Hand the request to a process-wide `pool::RendererPool` (with the `render` feature enabled).
//! 3. Serve the resulting [`RenderedImage`] with the MIME type from
//!    [`RenderFormat::content_type`].

#[cfg(all(
    feature = "render",
    not(any(target_os = "linux", target_os = "macos", target_os = "windows"))
))]
compile_error!("the render feature is supported only on Linux, macOS, and Windows");

#[cfg(all(feature = "render-opengl", not(target_os = "linux")))]
compile_error!("the render-opengl feature is supported only on Linux");

pub mod static_map;
pub mod types;

pub use static_map::{StaticTarget, StaticTargetError};
pub use types::{
    MAX_IMAGE_DIMENSION, MAX_SCALE, ParseRenderFormatError, RenderCamera, RenderFormat,
    RenderRequest, RenderRequestError, RenderedImage,
};

#[cfg(feature = "render")]
pub mod encode;
#[cfg(feature = "render")]
pub mod native;
#[cfg(feature = "render")]
pub mod overlay;
#[cfg(feature = "render")]
pub mod pool;

#[cfg(feature = "render")]
pub use overlay::{
    GeoPoint, MarkerOverlay, OverlayItem, PathOverlay, calculate_bounds, decode_polyline,
    draw_overlays, expand_overlays, parse_geojson, parse_marker, parse_path,
};

#[cfg(feature = "render")]
pub use encode::encode_rgba;
#[cfg(feature = "render")]
pub use mln_rs::mln_engine::storage::{
    Kind as ResourceKind, Resource, ResourceError, Response as ResourceResponse,
    chrono::Timestamp,
    response::{Caching as ResourceCaching, Reason as ResourceErrorReason},
};
#[cfg(feature = "render")]
pub use mln_rs::{ResourceProvider, ResourceRequest};
#[cfg(feature = "render")]
pub use native::MapLibreRenderer;
#[cfg(feature = "render")]
pub use pool::{PoolConfig, RendererPool};
