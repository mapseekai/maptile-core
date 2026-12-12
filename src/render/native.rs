//! Offscreen rendering with a reusable MapLibre runtime and device.

#[cfg(feature = "render-bench")]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use image::RgbaImage;
use mln_rs::mln_engine::camera::{CameraOptions, CameraUpdate, CameraUpdateMode, LogicalExtent};
use mln_rs::mln_engine::map::MapMode;
use mln_rs::mln_style::geo::{LatLng, WrapMode};
use mln_rs::mln_style::size::Size;
use mln_rs::{
    AttachOptions, BackendType, Completion, Device, DeviceOptions, Map, MapOptions, RenderSession,
    RenderTarget, Runtime, RuntimeOptions,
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

pub(super) fn create_runtime(provider: Option<SharedResourceProvider>) -> MaptileResult<Runtime> {
    create_runtime_with_wait(provider, &RenderWait::new(None))
}

fn create_runtime_with_wait(
    provider: Option<SharedResourceProvider>,
    wait: &RenderWait<'_>,
) -> MaptileResult<Runtime> {
    // Each runtime owns a separate in-memory resource cache.
    let runtime = Runtime::new(&RuntimeOptions::default())
        .map_err(|error| native_error("runtime creation", error))?;
    if let Some(provider) = provider {
        wait.finish(
            "resource provider setup",
            runtime.set_resource_provider(provider),
        )?;
    }
    Ok(runtime)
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

fn native_error(operation: &str, error: mln_rs::Error) -> MaptileError {
    MaptileError::Render(format!("{operation} failed: {error}"))
}

fn finish_with_cleanup<T>(
    result: MaptileResult<T>,
    cleanup: MaptileResult<()>,
) -> MaptileResult<T> {
    if let (Err(primary), Err(secondary)) = (&result, &cleanup) {
        tracing::warn!(%primary, %secondary, "MapLibre cleanup also failed");
    }
    result.and_then(|value| cleanup.map(|()| value))
}

fn release_map(map: &Map) -> MaptileResult<()> {
    map.release()
        .and_then(Completion::wait)
        .map_err(|error| native_error("map release", error))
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

    fn finish<T: Send + 'static>(
        &self,
        operation: &str,
        submitted: Result<Completion<T>, mln_rs::Error>,
    ) -> MaptileResult<T> {
        let completion = submitted.map_err(|error| native_error(operation, error))?;
        let (sender, receiver) = mpsc::channel();
        completion.on_complete(move |result| {
            let _ = sender.send(result);
        });
        loop {
            if self.is_cancelled.is_some_and(|is_cancelled| is_cancelled()) {
                return Err(MaptileError::Deadline);
            }
            let remaining = self.deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                tracing::debug!(operation, "native render deadline expired");
                return Err(MaptileError::Deadline);
            }
            let timeout = if self.is_cancelled.is_some() {
                remaining.min(CANCEL_CHECK_INTERVAL)
            } else {
                remaining
            };
            match receiver.recv_timeout(timeout) {
                Ok(result) => return result.map_err(|error| native_error(operation, error)),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(MaptileError::Render(format!(
                        "{operation} lost its completion"
                    )));
                }
            }
        }
    }
}

struct RenderMap {
    session: RenderSession,
    map: Map,
    extent: LogicalExtent,
    loaded_style: Option<blake3::Hash>,
}

impl RenderMap {
    fn new(
        runtime: &Runtime,
        device: &Device,
        extent: LogicalExtent,
        wait: &RenderWait<'_>,
    ) -> MaptileResult<Self> {
        let mut options = MapOptions::default();
        options.map.map_mode = MapMode::Static;
        options.map.size = extent.size;
        options.map.pixel_ratio = extent.scale_factor as f32;
        let (map, created) = runtime
            .create_map(options)
            .map_err(|error| native_error("map creation", error))?;
        let attach = wait.finish("map creation", Ok(created)).and_then(|_| {
            map.attach(
                RenderTarget::Offscreen {
                    size: extent.size,
                    device: Some(device.clone()),
                },
                AttachOptions::default(),
            )
            .map_err(|error| native_error("offscreen session creation", error))
        });
        let (session, attached) = match attach {
            Ok(pair) => pair,
            Err(error) => return finish_with_cleanup(Err(error), release_map(&map)),
        };
        let state = Self {
            session,
            map,
            extent,
            loaded_style: None,
        };
        if let Err(error) = wait.finish("offscreen session attachment", Ok(attached)) {
            return finish_with_cleanup(Err(error), state.close());
        }
        #[cfg(feature = "render-bench")]
        RENDERER_CONSTRUCTIONS.fetch_add(1, Ordering::Relaxed);
        Ok(state)
    }

    fn render(
        &mut self,
        request: &RenderRequest,
        extent: LogicalExtent,
        physical_size: Size,
        wait: &RenderWait<'_>,
    ) -> MaptileResult<RgbaImage> {
        if self.extent != extent {
            wait.finish("offscreen resize", self.session.resize(extent))?;
            self.extent = extent;
        }

        let style_hash = blake3::hash(request.style_json.as_bytes());
        if self.loaded_style != Some(style_hash) {
            // The runtime associates style and still image completions with the originating map command.
            wait.finish("style load", self.map.set_style_json(&request.style_json))?;
            self.loaded_style = Some(style_hash);
            #[cfg(feature = "render-bench")]
            SUCCESSFUL_STYLE_LOADS.fetch_add(1, Ordering::Relaxed);
        }

        let camera = request.camera;
        wait.finish(
            "camera update",
            self.map.update_camera(CameraUpdate {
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
            }),
        )?;
        wait.finish("still render", self.map.request_still_image())?;
        self.session
            .drain_frame_results()
            .map_err(|error| native_error("frame result drain", error))?;
        let readback = wait.finish("texture readback", self.session.read_texture())?;

        straight_rgba(readback.data, readback.size, physical_size)
    }

    fn close(self) -> MaptileResult<()> {
        let session = self
            .session
            .release()
            .and_then(Completion::wait)
            .map_err(|error| native_error("session release", error));
        finish_with_cleanup(session, release_map(&self.map))
    }
}

impl Drop for RenderMap {
    fn drop(&mut self) {
        // Detach the session thread before mln-rs drops its last handle.
        let _ = self.session.dispose();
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
pub struct MapLibreRenderer {
    map: Option<RenderMap>,
    runtime: Runtime,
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

    /// Finish using this renderer and wait for its native map and session to release their resources.
    ///
    /// Call this on a blocking thread to observe completion and release failures.
    ///
    /// # Errors
    ///
    /// Returns a render error when the native session or map cannot be released.
    pub fn close(self) -> MaptileResult<()> {
        self.map.map_or(Ok(()), RenderMap::close)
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
        let runtime = create_runtime(provider.clone())?;
        Self::with_runtime((width, height), pixel_ratio, runtime, provider)
    }

    pub(super) fn with_runtime(
        initial_size: (u32, u32),
        pixel_ratio: f32,
        runtime: Runtime,
        provider: Option<SharedResourceProvider>,
    ) -> MaptileResult<Self> {
        Ok(Self {
            map: None,
            runtime,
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
            let runtime = create_runtime_with_wait(self.provider.clone(), &wait)?;
            let mut map = RenderMap::new(&runtime, &self.device, extent, &wait)?;
            let image = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                map.render(request, extent, physical_size, &wait)
            }));
            let cleanup = map.close();
            return finish_with_cleanup(
                image.unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
                cleanup,
            );
        }

        // mln-rs resizes the canvas but keeps previously loaded {ratio} tiles on the map.
        if let Some(stale) = self
            .map
            .take_if(|map| map.extent.scale_factor != extent.scale_factor)
        {
            stale.close()?;
        }
        let map = match &mut self.map {
            Some(map) => map,
            slot @ None => {
                let initial_extent =
                    checked_extent(self.initial_size.0, self.initial_size.1, pixel_ratio)
                        .map_or(extent, |(initial_extent, _)| initial_extent);
                slot.insert(RenderMap::new(
                    &self.runtime,
                    &self.device,
                    initial_extent,
                    &wait,
                )?)
            }
        };
        let image = map.render(request, extent, physical_size, &wait);
        if image.is_err()
            && let Some(map) = self.map.take()
        {
            return finish_with_cleanup(image, map.close());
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
        let error = wait
            .finish("still render", Ok(Completion::ready(Ok(()))))
            .unwrap_err();
        assert_eq!(error.kind(), crate::error::ErrorKind::Deadline);
        assert!(error.is_retryable());
    }

    #[test]
    fn close_reports_session_failure_and_still_releases_the_map() {
        let mut renderer = MapLibreRenderer::new(16, 16, 1.0).unwrap();
        let request = RenderRequest::for_tile(
            r#"{"version":8,"sources":{},"layers":[]}"#,
            0,
            0,
            0,
            1,
            crate::render::RenderFormat::Png,
        );
        renderer.render_rgba(&request).unwrap();
        let native = renderer.map.as_ref().unwrap();
        let map = native.map.clone();
        native.session.release().unwrap().wait().unwrap();

        let error = renderer.close().unwrap_err();
        assert!(error.to_string().contains("session release"), "{error}");
        assert!(map.release().is_err(), "close should also release the map");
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
