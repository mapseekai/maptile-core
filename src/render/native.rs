//! Offscreen rendering with a reusable MapLibre context and device.

#[cfg(feature = "render-bench")]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use image::RgbaImage;
use mln_rs::mln_engine::camera::{
    CameraLimits, CameraOptions, CameraSettingsOptions, CameraUpdate, CameraUpdateMode,
    LogicalExtent,
};
use mln_rs::mln_engine::map::MapMode;
use mln_rs::mln_style::geo::{LatLng, WrapMode};
use mln_rs::mln_style::size::Size;
use mln_rs::{
    BackendType, Context, ContextOptions, DemandMode, Device, DeviceOptions, Map, MapOptions,
    MapTarget,
};

use crate::error::{MaptileError, MaptileResult};
use crate::render::{
    MAX_IMAGE_DIMENSION, MAX_SCALE, RenderRequest, RenderRequestError, RenderedImage, ResourceKind,
    ResourceProvider, ResourceRequest,
};

const NATIVE_TIMEOUT: Duration = Duration::from_secs(60);
const CANCEL_CHECK_INTERVAL: Duration = Duration::from_millis(20);

#[cfg(feature = "render-bench")]
static RENDERER_CONSTRUCTIONS: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "render-bench")]
static SUCCESSFUL_STYLE_LOADS: AtomicU64 = AtomicU64::new(0);

/// Benchmark-only lifecycle observations for the native renderer adapter.
#[cfg(feature = "render-bench")]
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BenchmarkLifecycleCounts {
    /// Successfully attached offscreen maps, including isolated maps.
    pub renderer_constructions: u64,
    /// Style documents parsed by their map.
    pub successful_style_loads: u64,
}

/// Snapshot benchmark-only renderer lifecycle counters.
#[cfg(feature = "render-bench")]
#[doc(hidden)]
#[must_use]
pub fn benchmark_lifecycle_counts() -> BenchmarkLifecycleCounts {
    BenchmarkLifecycleCounts {
        renderer_constructions: RENDERER_CONSTRUCTIONS.load(Ordering::Relaxed),
        successful_style_loads: SUCCESSFUL_STYLE_LOADS.load(Ordering::Relaxed),
    }
}

/// Reset benchmark-only lifecycle counters between sequential benchmark groups.
///
/// The benchmark harness must ensure no renderer worker is active while this
/// function runs; reset is not an atomic snapshot across both counters.
#[cfg(feature = "render-bench")]
#[doc(hidden)]
pub fn reset_benchmark_lifecycle_counts() {
    RENDERER_CONSTRUCTIONS.store(0, Ordering::Relaxed);
    SUCCESSFUL_STYLE_LOADS.store(0, Ordering::Relaxed);
}

#[derive(Clone)]
pub(super) struct SharedResourceProvider(Arc<dyn ResourceProvider>);

impl SharedResourceProvider {
    pub(super) fn new(provider: impl ResourceProvider) -> Self {
        Self(Arc::new(provider))
    }
}

impl ResourceProvider for SharedResourceProvider {
    fn serves(&self, kind: ResourceKind, url: &str) -> bool {
        self.0.serves(kind, url)
    }

    fn request(&self, request: ResourceRequest) {
        self.0.request(request);
    }
}

pub(super) fn create_context(provider: Option<SharedResourceProvider>) -> MaptileResult<Context> {
    let context = mln_rs::context(&ContextOptions::default())
        .map_err(|error| native_error("context creation", error))?;
    if let Some(provider) = provider {
        context.set_resource_provider(provider);
    }
    Ok(context)
}

fn create_device() -> MaptileResult<Device> {
    let backend = if cfg!(target_os = "macos") {
        BackendType::Metal
    } else if cfg!(target_os = "windows") {
        BackendType::D3D12
    } else if cfg!(feature = "render-opengl") {
        BackendType::OpenGL
    } else {
        BackendType::Vulkan
    };

    Device::with_backend(backend, DeviceOptions::default())
        .map_err(|error| native_error("graphics device creation", error))
}

fn checked_extent(
    width: u32,
    height: u32,
    pixel_ratio: f32,
) -> MaptileResult<(LogicalExtent, Size)> {
    if !pixel_ratio.is_finite() || pixel_ratio <= 0.0 || pixel_ratio > f32::from(MAX_SCALE) {
        return Err(MaptileError::Render(format!(
            "pixel ratio must be finite, positive and at most {MAX_SCALE}"
        )));
    }
    let extent = LogicalExtent::new(Size { width, height }, f64::from(pixel_ratio));
    if extent.size.is_empty() {
        return Err(RenderRequestError::ZeroDimension.into());
    }
    let Size { width, height } = extent
        .physical_size()
        .ok_or_else(|| MaptileError::Render("rendered image dimensions overflow".into()))?;
    if width == 0 || height == 0 {
        return Err(RenderRequestError::ZeroDimension.into());
    }
    if width > MAX_IMAGE_DIMENSION || height > MAX_IMAGE_DIMENSION {
        return Err(RenderRequestError::TooLarge {
            width,
            height,
            max: MAX_IMAGE_DIMENSION,
        }
        .into());
    }
    Ok((extent, Size { width, height }))
}

fn native_error(operation: &str, error: impl std::fmt::Display) -> MaptileError {
    MaptileError::Render(format!("{operation} failed: {error}"))
}

struct RenderWait<'a> {
    deadline: Instant,
    is_cancelled: Option<&'a dyn Fn() -> bool>,
}

impl<'a> RenderWait<'a> {
    fn new(is_cancelled: Option<&'a dyn Fn() -> bool>) -> Self {
        Self {
            deadline: Instant::now() + NATIVE_TIMEOUT,
            is_cancelled,
        }
    }

    fn remaining(&self) -> MaptileResult<Duration> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || self.is_cancelled.is_some_and(|is_cancelled| is_cancelled()) {
            return Err(MaptileError::Deadline);
        }
        Ok(if self.is_cancelled.is_some() {
            remaining.min(CANCEL_CHECK_INTERVAL)
        } else {
            remaining
        })
    }
}

struct RenderMap {
    map: Map,
    extent: LogicalExtent,
    loaded_style: Option<blake3::Hash>,
    reports: mpsc::Receiver<()>,
}

impl RenderMap {
    fn new(context: &Context, device: &Device, extent: LogicalExtent) -> MaptileResult<Self> {
        let mut map = context
            .create_map(MapOptions {
                map_mode: MapMode::Static,
                size: extent.size,
                scale_factor: extent.scale_factor,
                ..MapOptions::default()
            })
            .map_err(|error| native_error("map creation", error))?;
        // Static requests need the same bearing and pitch range at every zoom.
        let limits = CameraLimits::fixed();
        map.set_camera_settings(&CameraSettingsOptions {
            bearing: Some(limits.bearing),
            max_pitch: Some(limits.max_pitch),
            ..CameraSettingsOptions::default()
        })
        .map_err(|error| native_error("camera settings", error))?;
        map.set_target(MapTarget::Offscreen {
            size: extent.size,
            device: Some(device.clone()),
        })
        .map_err(|error| native_error("offscreen target attachment", error))?;

        let (wake, reports) = mpsc::sync_channel(1);
        map.set_reports_waker(Some(Arc::new(move || {
            let _ = wake.try_send(());
        })));
        #[cfg(feature = "render-bench")]
        RENDERER_CONSTRUCTIONS.fetch_add(1, Ordering::Relaxed);
        Ok(Self {
            map,
            extent,
            loaded_style: None,
            reports,
        })
    }

    fn render(
        &mut self,
        request: &RenderRequest,
        extent: LogicalExtent,
        physical_size: Size,
        wait: &RenderWait<'_>,
    ) -> MaptileResult<RgbaImage> {
        wait.remaining()?;
        if self.extent != extent {
            self.map
                .resize(extent)
                .map_err(|error| native_error("offscreen resize", error))?;
            self.extent = extent;
        }

        let style_hash = blake3::hash(request.style_json.as_bytes());
        if self.loaded_style != Some(style_hash) {
            self.map
                .set_style_json(&request.style_json)
                .map_err(|error| native_error("style load", error))?;
            self.loaded_style = Some(style_hash);
            #[cfg(feature = "render-bench")]
            SUCCESSFUL_STYLE_LOADS.fetch_add(1, Ordering::Relaxed);
        }

        let camera = request.camera;
        self.map.update_camera(&CameraUpdate {
            mode: CameraUpdateMode::Jump,
            camera: CameraOptions {
                center: Some(LatLng::saturating(
                    camera.lat,
                    camera.lon,
                    WrapMode::Unwrapped,
                )),
                zoom: Some(camera.zoom),
                bearing: Some(camera.bearing),
                pitch: Some(camera.pitch),
                ..CameraOptions::default()
            },
            ..CameraUpdate::default()
        });
        self.map
            .request_still_image()
            .map_err(|error| native_error("still render", error))?;

        let result = loop {
            wait.remaining()?;
            self.map.drain_events();
            drop(self.map.drain_command_ends());
            if let Some(result) = self.map.take_still_image() {
                break result;
            }
            self.map
                .render(DemandMode::IfChanged)
                .map_err(|error| native_error("still render", error))?;
            if let Some(result) = self.map.take_still_image() {
                break result;
            }
            if self.map.pending_still_image().is_none() {
                return Err(MaptileError::Render(
                    "still render ended without a result".into(),
                ));
            }
            if !self.map.has_reports() {
                match self.reports.recv_timeout(wait.remaining()?) {
                    Ok(()) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        return Err(MaptileError::Render(
                            "still render lost its wake signal".into(),
                        ));
                    }
                }
            }
        };
        result.map_err(|error| native_error("still render", error))?;

        wait.remaining()?;
        let readback = self
            .map
            .read_pixels()
            .map_err(|error| native_error("texture readback", error))?;
        wait.remaining()?;
        straight_rgba(readback.data, readback.size, physical_size)
    }
}

fn straight_rgba(mut data: Vec<u8>, size: Size, expected: Size) -> MaptileResult<RgbaImage> {
    let expected_bytes = expected.width as usize * expected.height as usize * 4;
    if size != expected || data.len() != expected_bytes {
        return Err(MaptileError::Render(format!(
            "renderer returned {}x{} and {} RGBA bytes, expected {}x{} and {expected_bytes} bytes",
            size.width,
            size.height,
            data.len(),
            expected.width,
            expected.height
        )));
    }
    for pixel in data.as_chunks_mut::<4>().0 {
        let alpha = u16::from(pixel[3]);
        if alpha == 0 {
            pixel[..3].fill(0);
        } else if alpha != 255 {
            for channel in &mut pixel[..3] {
                let straight = (255 * u16::from(*channel) + alpha / 2) / alpha;
                *channel = straight.min(255) as u8;
            }
        }
    }
    RgbaImage::from_raw(size.width, size.height, data)
        .ok_or_else(|| MaptileError::Render("invalid RGBA readback dimensions".into()))
}

/// A synchronous MapLibre renderer with a reusable graphics device and map.
/// Construct and use it on one thread. Use the renderer pool for concurrent work.
pub struct MapLibreRenderer {
    map: Option<RenderMap>,
    context: Context,
    device: Device,
    provider: Option<SharedResourceProvider>,
    initial_size: (u32, u32),
    pixel_ratio: f32,
}

impl std::fmt::Debug for MapLibreRenderer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MapLibreRenderer")
            .field("pixel_ratio", &self.pixel_ratio)
            .field("initial_size", &self.initial_size)
            .finish_non_exhaustive()
    }
}

impl MapLibreRenderer {
    /// Build a renderer with an initial logical size and fixed pixel ratio.
    ///
    /// # Errors
    ///
    /// Returns a render error for an invalid extent or unavailable graphics device.
    pub fn new(width: u32, height: u32, pixel_ratio: f32) -> MaptileResult<Self> {
        Self::build(width, height, pixel_ratio, None)
    }

    /// Finish using this renderer and release its native map and target.
    /// Call this on a blocking thread to allow native cleanup to finish.
    pub fn close(self) -> MaptileResult<()> {
        drop(self);
        Ok(())
    }

    /// Build a renderer with a provider for this renderer's network resources.
    ///
    /// The provider also serves this renderer's isolated requests, whose maps
    /// and caches are separate. Its callback should hand off slow work and
    /// call [`ResourceRequest::pass_through`] only for allowed native fetches.
    /// Local file, asset and archive URLs use the engine's built-in loaders.
    /// Use trusted styles and source metadata, or isolate the rendering process.
    ///
    /// # Errors
    ///
    /// Returns a render error for invalid options or native setup failures.
    pub fn with_resource_provider(
        width: u32,
        height: u32,
        pixel_ratio: f32,
        provider: impl ResourceProvider,
    ) -> MaptileResult<Self> {
        Self::build(
            width,
            height,
            pixel_ratio,
            Some(SharedResourceProvider::new(provider)),
        )
    }

    fn build(
        width: u32,
        height: u32,
        pixel_ratio: f32,
        provider: Option<SharedResourceProvider>,
    ) -> MaptileResult<Self> {
        checked_extent(width, height, pixel_ratio)?;
        let context = create_context(provider.clone())?;
        Self::with_context((width, height), pixel_ratio, context, provider)
    }

    pub(super) fn with_context(
        initial_size: (u32, u32),
        pixel_ratio: f32,
        context: Context,
        provider: Option<SharedResourceProvider>,
    ) -> MaptileResult<Self> {
        Ok(Self {
            map: None,
            context,
            device: create_device()?,
            provider,
            initial_size,
            pixel_ratio,
        })
    }

    fn render_image(
        &mut self,
        request: &RenderRequest,
        pixel_ratio: f32,
        is_cancelled: Option<&dyn Fn() -> bool>,
    ) -> MaptileResult<RgbaImage> {
        let (extent, physical_size) = checked_extent(request.width, request.height, pixel_ratio)?;
        let wait = RenderWait::new(is_cancelled);
        if request.isolate_native_state {
            let context = create_context(self.provider.clone())?;
            return RenderMap::new(&context, &self.device, extent)?.render(
                request,
                extent,
                physical_size,
                &wait,
            );
        }

        // mln-rs resizes the canvas but keeps previously loaded {ratio} tiles on the map.
        if self
            .map
            .as_ref()
            .is_some_and(|map| map.extent.scale_factor != extent.scale_factor)
        {
            self.map = None;
        }
        let map = match &mut self.map {
            Some(map) => map,
            slot @ None => {
                let initial_extent =
                    checked_extent(self.initial_size.0, self.initial_size.1, pixel_ratio)
                        .map_or(extent, |(initial_extent, _)| initial_extent);
                slot.insert(RenderMap::new(&self.context, &self.device, initial_extent)?)
            }
        };
        let image = map.render(request, extent, physical_size, &wait);
        if image.is_err() {
            self.map = None;
        }
        image
    }

    /// Render synchronously as straight RGBA, with this renderer's pixel ratio.
    ///
    /// # Errors
    ///
    /// Returns [`MaptileError::Deadline`] if native rendering times out, or a
    /// render error for an invalid request or native failure.
    pub fn render_rgba(&mut self, request: &RenderRequest) -> MaptileResult<(Vec<u8>, u32, u32)> {
        request.camera.validate()?;
        let image = self.render_image(request, self.pixel_ratio, None)?;
        let (width, height) = image.dimensions();
        Ok((image.into_raw(), width, height))
    }

    /// Render synchronously, apply the requested overlays, and encode the image.
    ///
    /// # Errors
    ///
    /// Returns [`MaptileError::Deadline`] if native rendering times out, or an
    /// error for an invalid request, native failure or encoding failure.
    pub fn render(&mut self, request: &RenderRequest) -> MaptileResult<RenderedImage> {
        request.camera.validate()?;
        self.render_encoded(request, self.pixel_ratio, None)
    }

    pub(super) fn render_encoded(
        &mut self,
        request: &RenderRequest,
        pixel_ratio: f32,
        is_cancelled: Option<&dyn Fn() -> bool>,
    ) -> MaptileResult<RenderedImage> {
        let mut image = self.render_image(request, pixel_ratio, is_cancelled)?;
        if let Some(items) = request.overlay_items.as_deref()
            && !items.is_empty()
        {
            let (paths, markers) = crate::render::overlay::expand_overlays(items);
            crate::render::overlay::draw_overlays(
                &mut image,
                &paths,
                &markers,
                request.camera.lon,
                request.camera.lat,
                request.camera.zoom,
                pixel_ratio,
            );
        }
        let (width, height) = image.dimensions();
        Ok(RenderedImage {
            bytes: crate::render::encode::encode_image(&image, request.format)?,
            format: request.format,
            width,
            height,
        })
    }

    /// Pixel ratio this renderer was constructed with.
    #[must_use]
    pub fn pixel_ratio(&self) -> f32 {
        self.pixel_ratio
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_native_wait_returns_a_retryable_deadline() {
        let wait = RenderWait {
            deadline: Instant::now(),
            is_cancelled: None,
        };
        let error = wait.remaining().unwrap_err();
        assert_eq!(error.kind(), crate::error::ErrorKind::Deadline);
        assert!(error.is_retryable());
    }

    #[test]
    fn readback_validates_size_and_returns_straight_alpha() {
        let size = Size::new(2, 1);
        assert!(straight_rgba(vec![0; 4], size, size).is_err());
        assert!(straight_rgba(vec![0; 8], Size::new(1, 2), size).is_err());

        let image = straight_rgba(vec![100, 50, 25, 128, 1, 2, 3, 0], size, size).unwrap();
        assert_eq!(image.as_raw(), &[199, 100, 50, 128, 0, 0, 0, 0]);
    }
}
