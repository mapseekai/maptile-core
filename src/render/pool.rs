//! Fixed worker pool for offscreen MapLibre renders.
//!
//! Each named OS thread constructs, uses, resets, and drops its own renderer
//! state. Callers submit work through one shared bounded queue, which provides
//! backpressure while allowing idle workers to pick up any request.

use crate::error::{MaptileError, MaptileResult};
use crate::render::native::{MapLibreRenderer, SharedResourceProvider, create_runtime};
use crate::render::{RenderRequest, RenderedImage, ResourceProvider};
use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::thread::{self, JoinHandle};

/// Pool configuration.
#[derive(Debug, Clone)]
pub struct PoolConfig {
    /// Number of durable render threads. Must be positive.
    pub max_concurrent: usize,
    /// Initial canvas size for renderers created by a worker.
    pub default_size: (u32, u32),
    /// Bounded queue slots allocated per worker. Zero is rejected.
    pub queue_depth_per_worker: usize,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            max_concurrent: 4,
            default_size: (512, 512),
            queue_depth_per_worker: 4,
        }
    }
}

struct ValidatedPoolConfig {
    worker_count: usize,
    queue_capacity: usize,
}

impl PoolConfig {
    fn validated(&self) -> MaptileResult<ValidatedPoolConfig> {
        if self.queue_depth_per_worker == 0 {
            return Err(MaptileError::Config(
                "renderer queue_depth_per_worker must be greater than zero".into(),
            ));
        }
        let worker_count = self.max_concurrent;
        if worker_count == 0 {
            return Err(MaptileError::Config(
                "renderer max_concurrent must be positive".into(),
            ));
        }
        let queue_capacity = worker_count
            .checked_mul(self.queue_depth_per_worker)
            .ok_or_else(|| MaptileError::Config("renderer queue capacity overflow".into()))?;
        Ok(ValidatedPoolConfig {
            worker_count,
            queue_capacity,
        })
    }
}

trait RenderBackend: 'static {
    type Output: Send + 'static;

    fn render(
        &mut self,
        request: &RenderRequest,
        is_cancelled: &dyn Fn() -> bool,
    ) -> MaptileResult<Self::Output>;
    fn reset(&mut self) -> MaptileResult<()>;
}

struct RenderJob<O> {
    request: RenderRequest,
    response: tokio::sync::oneshot::Sender<MaptileResult<O>>,
    keepalive: Option<RenderKeepalive>,
}

pub type RenderKeepalive = Box<dyn Any + Send + 'static>;

enum WorkerMessage<O> {
    Render(RenderJob<O>),
    Shutdown,
}

fn panic_message(payload: &(dyn Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("non-string panic payload")
}

fn worker_loop<B: RenderBackend>(
    receiver: flume::Receiver<WorkerMessage<B::Output>>,
    mut backend: B,
) {
    while let Ok(message) = receiver.recv() {
        match message {
            WorkerMessage::Render(job) => {
                if job.response.is_closed() {
                    continue;
                }
                let _keepalive = job.keepalive;
                let result = catch_unwind(AssertUnwindSafe(|| {
                    backend.render(&job.request, &|| job.response.is_closed())
                }));
                match result {
                    Ok(result) => {
                        let _ = job.response.send(result);
                    }
                    Err(render_panic) => {
                        tracing::error!(
                            panic = panic_message(render_panic.as_ref()),
                            "render backend panicked"
                        );
                        let reset = catch_unwind(AssertUnwindSafe(|| backend.reset()));
                        let message = match reset {
                            Ok(Ok(())) => "render worker panicked and reset native state",
                            Ok(Err(error)) => {
                                tracing::error!(%error, "render backend reset failed");
                                "render worker panicked; native-state reset failed"
                            }
                            Err(reset_panic) => {
                                tracing::error!(
                                    panic = panic_message(reset_panic.as_ref()),
                                    "render backend reset also panicked"
                                );
                                "render worker panicked; native-state reset also panicked"
                            }
                        };
                        let _ = job.response.send(Err(MaptileError::Render(message.into())));
                    }
                }
            }
            WorkerMessage::Shutdown => break,
        }
    }
    if let Err(error) = backend.reset() {
        tracing::warn!(%error, "failed to release renderer on worker shutdown");
    }
}

struct WorkerGroup<O: Send + 'static> {
    sender: Option<flume::Sender<WorkerMessage<O>>>,
    handles: Vec<JoinHandle<()>>,
}

impl<O: Send + 'static> WorkerGroup<O> {
    fn sender(&self) -> &flume::Sender<WorkerMessage<O>> {
        self.sender
            .as_ref()
            .expect("worker sender exists until pool shutdown")
    }

    fn shutdown_and_join(&mut self) {
        if let Some(sender) = self.sender.take() {
            for _ in 0..self.handles.len() {
                let _ = sender.send(WorkerMessage::Shutdown);
            }
            drop(sender);
        }
        for handle in self.handles.drain(..) {
            if let Err(worker_panic) = handle.join() {
                tracing::error!(
                    panic = panic_message(worker_panic.as_ref()),
                    "renderer worker thread terminated with a panic"
                );
            }
        }
    }
}

impl<O: Send + 'static> Drop for WorkerGroup<O> {
    fn drop(&mut self) {
        self.shutdown_and_join();
    }
}

fn spawn_worker_group<B, F>(
    worker_count: usize,
    queue_capacity: usize,
    backend_factory: F,
) -> MaptileResult<WorkerGroup<B::Output>>
where
    B: RenderBackend,
    F: Fn(usize) -> B + Clone + Send + 'static,
{
    let (sender, receiver) = flume::bounded(queue_capacity);
    let mut handles = Vec::with_capacity(worker_count);

    for index in 0..worker_count {
        let receiver = receiver.clone();
        let backend_factory = backend_factory.clone();
        match thread::Builder::new()
            .name(format!("maptile-render-{index}"))
            .spawn(move || worker_loop(receiver, backend_factory(index)))
        {
            Ok(handle) => handles.push(handle),
            Err(error) => {
                let mut group = WorkerGroup {
                    sender: Some(sender),
                    handles,
                };
                group.shutdown_and_join();
                return Err(MaptileError::Render(format!(
                    "failed to spawn render worker {index}: {error}"
                )));
            }
        }
    }

    Ok(WorkerGroup {
        sender: Some(sender),
        handles,
    })
}

struct WorkerState {
    default_size: (u32, u32),
    runtime: mln_rs::Runtime,
    provider: Option<SharedResourceProvider>,
    renderer: Option<MapLibreRenderer>,
}

impl RenderBackend for WorkerState {
    type Output = RenderedImage;

    fn render(
        &mut self,
        request: &RenderRequest,
        is_cancelled: &dyn Fn() -> bool,
    ) -> MaptileResult<Self::Output> {
        let pixel_ratio = f32::from(request.scale);
        let renderer = match &mut self.renderer {
            Some(renderer) => renderer,
            slot @ None => slot.insert(MapLibreRenderer::with_runtime(
                self.default_size,
                pixel_ratio,
                self.runtime.clone(),
                self.provider.clone(),
            )?),
        };
        renderer.render_encoded(request, pixel_ratio, Some(is_cancelled))
    }

    fn reset(&mut self) -> MaptileResult<()> {
        self.renderer.take().map_or(Ok(()), MapLibreRenderer::close)
    }
}

pub struct RendererPool {
    workers: WorkerGroup<RenderedImage>,
}

impl std::fmt::Debug for RendererPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RendererPool").finish_non_exhaustive()
    }
}

impl RendererPool {
    pub fn new(cfg: PoolConfig) -> MaptileResult<Self> {
        Self::build(cfg, None)
    }

    /// Build a pool whose workers share one provider for their network resources.
    ///
    /// Each isolated job gets its own runtime and resource cache. The
    /// provider may receive callbacks concurrently, including from isolated jobs.
    /// Local file, asset and archive URLs use the engine's built-in loaders.
    /// Use trusted styles and source metadata, or isolate the rendering process.
    ///
    /// To adapt an asynchronous tile reader, capture its Tokio runtime and
    /// cancel its read future when the engine no longer needs the resource.
    ///
    /// ```no_run
    /// use std::{future::Future, sync::Arc};
    /// use maptile_core::error::MaptileResult;
    /// use maptile_core::render::{PoolConfig, RendererPool, ResourceRequest, ResourceResponse};
    /// use tokio::{runtime::Handle, sync::oneshot};
    ///
    /// fn tile_pool<Fut>(
    ///     runtime: Handle,
    ///     read: impl Fn(String) -> Fut + Send + Sync + 'static,
    /// ) -> MaptileResult<RendererPool>
    /// where
    ///     Fut: Future<Output = ResourceResponse> + Send + 'static,
    /// {
    ///     let read = Arc::new(read);
    ///     RendererPool::with_resource_provider(PoolConfig::default(), move |request: ResourceRequest| {
    ///         let (cancel, cancelled) = oneshot::channel();
    ///         if request.on_cancel(move || { let _ = cancel.send(()); }).is_err() {
    ///             return;
    ///         }
    ///         let read = Arc::clone(&read);
    ///         let url = request.resource().url.clone();
    ///         runtime.spawn(async move {
    ///             tokio::select! {
    ///                 biased;
    ///                 _ = cancelled => {}
    ///                 response = async { read(url).await } => { let _ = request.respond(response); }
    ///             }
    ///         });
    ///     })
    /// }
    /// ```
    pub fn with_resource_provider(
        cfg: PoolConfig,
        provider: impl ResourceProvider,
    ) -> MaptileResult<Self> {
        Self::build(cfg, Some(SharedResourceProvider::new(provider)))
    }

    fn build(cfg: PoolConfig, provider: Option<SharedResourceProvider>) -> MaptileResult<Self> {
        let validated = cfg.validated()?;
        let default_size = cfg.default_size;
        let runtime = create_runtime(provider.clone())?;
        let workers = spawn_worker_group(
            validated.worker_count,
            validated.queue_capacity,
            move |_| WorkerState {
                default_size,
                runtime: runtime.clone(),
                provider: provider.clone(),
                renderer: None,
            },
        )?;
        Ok(Self { workers })
    }

    /// Render with a 100 ms queue admission timeout.
    /// Returns [`MaptileError::CapacityExhausted`] if admission times out.
    pub async fn render(&self, request: RenderRequest) -> MaptileResult<RenderedImage> {
        self.try_render_with_timeout(request, std::time::Duration::from_millis(100))
            .await
    }

    /// Apply a caller deadline across admission and execution. In-flight jobs
    /// keep their worker and resources until native work and cleanup finish.
    pub async fn render_until(
        &self,
        request: RenderRequest,
        admission_timeout: std::time::Duration,
        deadline: tokio::time::Instant,
    ) -> MaptileResult<RenderedImage> {
        if deadline <= tokio::time::Instant::now() {
            return Err(MaptileError::Deadline);
        }
        tokio::time::timeout_at(
            deadline,
            self.try_render_with_timeout(request, admission_timeout),
        )
        .await
        .map_err(|_| MaptileError::Deadline)?
    }

    /// Returns [`MaptileError::CapacityExhausted`] if the queue cannot accept
    /// the request within `admission_timeout`. This does not time out rendering.
    pub async fn try_render_with_timeout(
        &self,
        request: RenderRequest,
        admission_timeout: std::time::Duration,
    ) -> MaptileResult<RenderedImage> {
        self.try_render_with_timeout_and_keepalive(request, admission_timeout, None)
            .await
    }

    /// Like [`Self::try_render_with_timeout`], retaining `keepalive` through execution.
    pub async fn try_render_with_timeout_and_keepalive(
        &self,
        request: RenderRequest,
        admission_timeout: std::time::Duration,
        keepalive: Option<RenderKeepalive>,
    ) -> MaptileResult<RenderedImage> {
        let request = request.validate().map_err(MaptileError::from)?;
        let (response, receiver) = tokio::sync::oneshot::channel();
        submit_with_timeout(
            self.workers.sender(),
            RenderJob {
                request,
                response,
                keepalive,
            },
            admission_timeout,
        )
        .await?;
        receiver
            .await
            .map_err(|_| MaptileError::Render("render worker lost the response".into()))?
    }
}

async fn submit_with_timeout<O: Send + 'static>(
    sender: &flume::Sender<WorkerMessage<O>>,
    job: RenderJob<O>,
    admission_timeout: std::time::Duration,
) -> MaptileResult<()> {
    tokio::time::timeout(
        admission_timeout,
        sender.send_async(WorkerMessage::Render(job)),
    )
    .await
    .map_err(|_| MaptileError::CapacityExhausted)?
    .map_err(|_| MaptileError::Render("render queue closed before submission".into()))
}

#[cfg(test)]
#[path = "../../tests/render/pool.rs"]
mod tests;
