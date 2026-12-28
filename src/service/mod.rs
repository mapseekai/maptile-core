//! Public XYZ reads, ordered application layers and version-pinned export sessions.

pub(crate) mod engine;
mod export;

pub use crate::core::response::{MemberFailure, TileOutcome};
pub use export::{BatchPage, ExportCursor, ExportSession};

use std::sync::{Arc, OnceLock};

use futures_util::FutureExt;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, Span, field};

use self::engine::{CatalogService, check_output};
use crate::control::{CatalogEntry, SourceDescriptor};
use crate::error::{MaptileError, MaptileResult};
use crate::sources::{
    RasterPointQuery, RasterPointResponse, TileCoord, TileQuery, TileResponse,
    raster_coverage::{CoverageQuery, CoverageResponse, MAX_COVERAGE_BYTES},
    validate_tile_request,
};

/// Target parameters passed when requesting a tile or raster query.
#[derive(Clone, Copy, Debug)]
pub struct ReadTarget<'a> {
    pub source: &'a str,
    /// Opaque cache scope selected by the caller for the request's authorized visibility.
    pub scope: &'a str,
    pub query: Option<&'a TileQuery<'a>>,
    /// Absolute deadline for the dispatched read.
    pub deadline: Option<Instant>,
    /// Cancellation token for the dispatched read.
    pub cancellation: Option<&'a CancellationToken>,
}

impl<'a> ReadTarget<'a> {
    /// Construct a read target for `source` within cache isolation `scope`.
    #[must_use]
    pub fn new(source: &'a str, scope: &'a str) -> Self {
        Self {
            source,
            scope,
            query: None,
            deadline: None,
            cancellation: None,
        }
    }

    /// Pair this target with a tile coordinate to produce a [`TileRequest`].
    #[must_use]
    pub fn at(self, coord: TileCoord) -> TileRequest<'a> {
        TileRequest {
            target: self,
            coord,
        }
    }
}

/// A tile read request binding a [`ReadTarget`] to one [`TileCoord`].
#[derive(Clone, Copy, Debug)]
pub struct TileRequest<'a> {
    pub target: ReadTarget<'a>,
    pub coord: TileCoord,
}

#[derive(Clone, Copy)]
enum ReadMode {
    Online,
    Export,
}

/// Request validated against a pinned [`CatalogSnapshot`](crate::control::CatalogSnapshot)
/// before layer dispatch.
pub struct ValidatedTileRequest<'a> {
    request: TileRequest<'a>,
    mode: ReadMode,
    generation: u64,
    entry: &'a CatalogEntry,
}

impl std::fmt::Debug for ValidatedTileRequest<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ValidatedTileRequest")
            .field("source", &self.request.target.source)
            .field("scope", &self.request.target.scope)
            .field("coord", &self.request.coord)
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

impl<'a> ValidatedTileRequest<'a> {
    /// Return the original [`TileRequest`].
    #[must_use]
    pub fn request(&self) -> &TileRequest<'a> {
        &self.request
    }

    /// Return the resolved [`SourceDescriptor`] for the target entry.
    #[must_use]
    pub fn descriptor(&self) -> &SourceDescriptor {
        self.entry.descriptor()
    }

    /// Return the pinned catalog generation observed during admission.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

/// Middleware layer wrapping canonical tile reads inside [`TileStack`].
#[async_trait::async_trait]
pub trait TileLayer: Send + Sync + 'static {
    /// Handle an admitted `request` or continue with [`TileService::read`].
    ///
    /// Return directly to short-circuit the remaining layers and the source.
    async fn read(
        &self,
        request: &ValidatedTileRequest<'_>,
        next: TileService<'_>,
    ) -> MaptileResult<TileOutcome>;
}

/// One use of the remaining layers with the same admitted request.
pub struct TileService<'a> {
    layers: &'a [Box<dyn TileLayer>],
    engine: &'a CatalogService,
    request: &'a ValidatedTileRequest<'a>,
    checked: &'a OnceLock<TileResponse>,
}

impl std::fmt::Debug for TileService<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TileService")
            .field("layers_len", &self.layers.len())
            .field("request", &self.request)
            .finish_non_exhaustive()
    }
}

impl TileService<'_> {
    /// Continue with the same admitted request through the remaining layers.
    ///
    /// When no layer remains, read through [`CatalogService`].
    ///
    /// # Errors
    ///
    /// Propagates layer, cache-fill, or backend source errors.
    pub async fn read(self) -> MaptileResult<TileOutcome> {
        match self.layers.split_first() {
            Some((layer, layers)) => {
                layer
                    .read(self.request, TileService { layers, ..self })
                    .await
            }
            None => {
                let result = self.engine.read_canonical(self.request).await?;
                if let Some(tile) = result.tile()
                    && tile.info.encoding.is_encoded()
                {
                    let _ = self.checked.set(tile.clone());
                }
                Ok(result)
            }
        }
    }
}

/// Composable tile-serving entry point layering middleware over [`CatalogService`].
#[derive(Clone)]
pub struct TileStack {
    engine: Arc<CatalogService>,
    layers: Arc<[Box<dyn TileLayer>]>,
}

impl std::fmt::Debug for TileStack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TileStack")
            .field("engine", &self.engine)
            .field("layers_len", &self.layers.len())
            .finish_non_exhaustive()
    }
}

/// Builder for configuring ordered [`TileLayer`] middleware on a [`TileStack`].
///
/// Each call to [`layer`](Self::layer) returns the updated builder.
/// Use [`build`](Self::build) to keep the configured stack.
///
/// ```
/// # use maptile_core::prelude::*;
/// # fn configure(engine: std::sync::Arc<CatalogService>, layer: impl TileLayer) -> TileStack {
/// TileStack::builder(engine).layer(layer).build()
/// # }
/// ```
#[must_use = "call build() to create the configured TileStack"]
pub struct TileStackBuilder {
    engine: Arc<CatalogService>,
    layers: Vec<Box<dyn TileLayer>>,
}

impl std::fmt::Debug for TileStackBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TileStackBuilder")
            .field("engine", &self.engine)
            .field("layers_len", &self.layers.len())
            .finish_non_exhaustive()
    }
}

impl TileStackBuilder {
    /// Append a middleware layer executed after previously registered layers.
    ///
    /// ```compile_fail
    /// #![deny(unused_must_use)]
    /// # use maptile_core::prelude::*;
    /// # fn configure(engine: std::sync::Arc<CatalogService>, layer: impl TileLayer) {
    /// TileStack::builder(engine).layer(layer);
    /// # }
    /// ```
    pub fn layer(mut self, layer: impl TileLayer) -> Self {
        self.layers.push(Box::new(layer));
        self
    }

    /// Finalize the [`TileStack`] handle.
    ///
    /// ```compile_fail
    /// #![deny(unused_must_use)]
    /// # use maptile_core::prelude::*;
    /// # fn configure(engine: std::sync::Arc<CatalogService>) {
    /// TileStack::builder(engine).build();
    /// # }
    /// ```
    #[must_use]
    pub fn build(self) -> TileStack {
        TileStack {
            engine: self.engine,
            layers: self.layers.into(),
        }
    }
}

impl TileStack {
    /// Start building a [`TileStack`] backed by `engine`.
    pub fn builder(engine: Arc<CatalogService>) -> TileStackBuilder {
        TileStackBuilder {
            engine,
            layers: Vec::new(),
        }
    }

    /// Run an online tile read through layers in [registration order](TileStackBuilder::layer).
    ///
    /// The stack validates the request before running the layers. It checks the
    /// size and encoding of the tile returned to the caller.
    /// The target deadline and cancellation apply to the dispatched read, including
    /// response validation.
    ///
    /// See the [PMTiles read example][pmtiles-read] for a complete tile read.
    ///
    /// [pmtiles-read]: https://github.com/mapseekai/maptile-core/blob/main/examples/read_pmtiles.rs
    ///
    /// # Errors
    ///
    /// Propagates request, source, layer, cancellation, and deadline errors.
    pub async fn read(&self, request: TileRequest<'_>) -> MaptileResult<TileOutcome> {
        let snapshot = self.engine.catalog().snapshot();
        let generation = snapshot.generation();
        let span = tracing::debug_span!(
            "tile.read",
            source_id = request.target.source,
            z = request.coord.z,
            generation,
            outcome = field::Empty,
            error_kind = field::Empty
        );
        observe_read(&span, async {
            let entry = snapshot.entry(request.target.source, self.engine.limits())?;
            drop(snapshot);
            self.dispatch(generation, &entry, request, ReadMode::Online)
                .await
        })
        .await
    }

    async fn dispatch(
        &self,
        generation: u64,
        entry: &CatalogEntry,
        request: TileRequest<'_>,
        mode: ReadMode,
    ) -> MaptileResult<TileOutcome> {
        validate_tile_request(&[request.coord], request.target.query)?;
        entry.descriptor().validate_query(request.target.query)?;
        let pinned = ValidatedTileRequest {
            request: ReadTarget {
                source: &entry.descriptor().id,
                ..request.target
            }
            .at(request.coord),
            mode,
            generation,
            entry,
        };
        bounded(request.target, entry, self.read_pinned(&pinned)).await
    }

    pub(super) async fn read_pinned(
        &self,
        pinned: &ValidatedTileRequest<'_>,
    ) -> MaptileResult<TileOutcome> {
        if self.layers.is_empty() {
            return self.engine.read_canonical(pinned).await;
        }
        let checked = OnceLock::new();
        let result = TileService {
            layers: &self.layers,
            engine: &self.engine,
            request: pinned,
            checked: &checked,
        }
        .read()
        .await?;
        // Retain the checked allocation so its pointer cannot be reused by a rewrite.
        if !checked
            .get()
            .zip(result.tile())
            .is_some_and(|(before, after)| {
                before.info.encoding == after.info.encoding
                    && std::ptr::eq(before.data.as_ref(), after.data.as_ref())
            })
        {
            check_output(&result).await?;
        }
        Ok(result)
    }

    /// Raw raster samples and coverage use their own query shapes and bypass tile layers and cache.
    pub async fn raster_point(
        &self,
        target: ReadTarget<'_>,
        query: &RasterPointQuery,
    ) -> MaptileResult<RasterPointResponse> {
        if !query.x.is_finite() || !query.y.is_finite() || query.bidx.contains(&0) {
            return Err(MaptileError::InvalidRequest(
                "invalid raster point or band index".into(),
            ));
        }
        let entry = self.raster_entry(target)?;
        if let CatalogEntry::Source(slot) = &entry
            && slot.descriptor().capabilities.raster_point
        {
            return bounded(target, &entry, slot.point(query)).await;
        }
        Err(MaptileError::Unsupported("raster point query".into()))
    }

    /// Export a bounded raw raster coverage from a supporting raster source.
    ///
    /// # Errors
    ///
    /// Returns [`MaptileError::InvalidRequest`] for invalid query dimensions/bounds,
    /// [`MaptileError::Unsupported`] when the source cannot serve coverage, or
    /// [`MaptileError::PayloadTooLarge`] if the encoded result exceeds [`MAX_COVERAGE_BYTES`].
    pub async fn raster_coverage(
        &self,
        target: ReadTarget<'_>,
        query: Option<&CoverageQuery>,
    ) -> MaptileResult<CoverageResponse> {
        if let Some(query) = query {
            query.validate()?;
        }
        let entry = self.raster_entry(target)?;
        if let CatalogEntry::Source(slot) = &entry
            && slot.descriptor().capabilities.raster_coverage
        {
            let coverage = bounded(target, &entry, slot.coverage(query)).await?;
            if coverage.data.len() > MAX_COVERAGE_BYTES {
                return Err(MaptileError::PayloadTooLarge {
                    limit: MAX_COVERAGE_BYTES,
                });
            }
            return Ok(coverage);
        }
        Err(MaptileError::Unsupported("raster coverage".into()))
    }

    fn raster_entry(&self, target: ReadTarget<'_>) -> MaptileResult<CatalogEntry> {
        if target.query.is_some() {
            return Err(MaptileError::Unsupported(
                "tile options on a raw raster query".into(),
            ));
        }
        self.engine
            .catalog()
            .snapshot()
            .entry(target.source, self.engine.limits())
    }
}

fn observe_read(
    span: &Span,
    read: impl Future<Output = MaptileResult<TileOutcome>>,
) -> impl Future<Output = MaptileResult<TileOutcome>> {
    read.instrument(span.clone()).map(|result| {
        if !span.is_disabled() {
            let outcome = match &result {
                Ok(TileOutcome::Present(_)) => "present",
                Ok(TileOutcome::NoTile) => "no_tile",
                Ok(TileOutcome::Partial { .. }) => "partial",
                Err(error) => {
                    span.record("error_kind", field::debug(error.kind()));
                    "error"
                }
            };
            span.record("outcome", outcome);
        }
        result
    })
}

async fn bounded<T>(
    target: ReadTarget<'_>,
    entry: &CatalogEntry,
    read: impl Future<Output = MaptileResult<T>>,
) -> MaptileResult<T> {
    tokio::select! {
        biased;
        () = async { match target.cancellation {
            Some(token) => token.cancelled().await, None => std::future::pending().await,
        } } => Err(MaptileError::Cancelled),
        () = entry.revoked() => Err(MaptileError::Cancelled),
        () = async { match target.deadline {
            Some(deadline) if deadline <= Instant::now() => (),
            Some(deadline) => tokio::time::sleep_until(deadline).await, None => std::future::pending().await,
        } } => Err(MaptileError::Deadline),
        result = read => {
            if target.cancellation.is_some_and(CancellationToken::is_cancelled) ||
                entry.leaves().iter().any(|slot| slot.is_revoked()) {
                Err(MaptileError::Cancelled)
            } else if target.deadline.is_some_and(|deadline| deadline <= Instant::now()) {
                Err(MaptileError::Deadline)
            } else { result }
        },
    }
}

#[cfg(test)]
mod debug_tests {
    use super::*;
    use crate::{
        cache::TileCache,
        control::{CatalogSnapshot, CatalogUpdate, SourceCatalog},
        sources::raster_coverage::CoverageResponse,
        styles::LocalStyleStore,
    };

    fn assert_debug<T: std::fmt::Debug>() {}

    #[test]
    fn public_types_implement_debug() {
        assert_debug::<LocalStyleStore>();
        assert_debug::<CatalogSnapshot>();
        assert_debug::<CatalogUpdate>();
        assert_debug::<SourceCatalog>();
        assert_debug::<ValidatedTileRequest<'_>>();
        assert_debug::<TileService<'_>>();
        assert_debug::<TileStack>();
        assert_debug::<TileStackBuilder>();
        assert_debug::<ExportSession<'_>>();
        assert_debug::<CatalogService>();
        assert_debug::<CoverageResponse>();

        let service = Arc::new(CatalogService::new(TileCache::new(4, None, None).unwrap()));
        let stack = TileStack::builder(service.clone()).build();
        assert!(format!("{service:?}").contains("CatalogService"));
        assert!(format!("{stack:?}").contains("TileStack"));
    }
}
