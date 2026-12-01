//! Catalog service wiring versioned source snapshots, caching, and request coalescing.

use futures_util::FutureExt;

use super::{ReadMode, ValidatedTileRequest};
use crate::{
    cache::{
        ContentVersion, Flights, StyleHash, TileCache, TileCacheKey, hashing::canonical_render_hash,
    },
    control::{CompositeLimits, SourceCatalog, SourceDescriptor},
    core::response::TileOutcome,
    error::MaptileResult,
    sources::{MosaicPixelSelection, TileQuery, effective_pixel_selection},
};

/// Coordinates a [`SourceCatalog`], shared [`TileCache`], and in-flight fill deduplication.
pub struct CatalogService {
    flights: Flights,
    catalog: SourceCatalog,
    cache: TileCache,
}

impl std::fmt::Debug for CatalogService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CatalogService")
            .field("catalog", &self.catalog)
            .field("cache", &self.cache)
            .finish_non_exhaustive()
    }
}

impl CatalogService {
    /// Construct a catalog service using default [`CompositeLimits`].
    #[must_use]
    pub fn new(cache: TileCache) -> Self {
        Self {
            catalog: SourceCatalog::default(),
            cache,
            flights: Default::default(),
        }
    }

    /// Construct a catalog service with explicit [`CompositeLimits`].
    ///
    /// # Errors
    ///
    /// Returns [`crate::error::MaptileError::Config`] if any limit in `limits` is invalid.
    pub fn with_limits(cache: TileCache, limits: CompositeLimits) -> MaptileResult<Self> {
        limits.validate()?;
        Ok(Self {
            catalog: SourceCatalog::new(limits),
            cache,
            flights: Default::default(),
        })
    }

    /// Return the underlying versioned [`SourceCatalog`].
    #[must_use]
    pub fn catalog(&self) -> &SourceCatalog {
        &self.catalog
    }
    pub(super) fn limits(&self) -> CompositeLimits {
        self.catalog.limits()
    }

    pub(super) async fn read_canonical(
        &self,
        pinned: &ValidatedTileRequest<'_>,
    ) -> MaptileResult<TileOutcome> {
        let bypass = !pinned
            .descriptor()
            .cache_zoom
            .contains(pinned.request.coord.z)
            || pinned
                .request
                .target
                .query
                .is_some_and(TileQuery::bypasses_cache);
        let span = tracing::debug_span!(
            "tile.canonical",
            source_id = pinned.descriptor().id.as_ref(),
            z = pinned.request.coord.z,
            generation = pinned.generation(),
            cache_bypass = bypass,
            cache_hit = tracing::field::Empty,
            outcome = tracing::field::Empty,
            error_kind = tracing::field::Empty
        );
        super::observe_read(&span, self.read_with_cache(pinned, bypass, &span)).await
    }

    async fn read_with_cache(
        &self,
        pinned: &ValidatedTileRequest<'_>,
        bypass: bool,
        span: &tracing::Span,
    ) -> MaptileResult<TileOutcome> {
        let request = pinned.request;
        let query = request.target.query;
        let descriptor = pinned.descriptor();
        if bypass {
            let result = pinned
                .entry
                .read(request.coord, query, self.limits())
                .await?;
            check_output(&result).await?;
            return Ok(result);
        }
        let style = query.and_then(|q| q.style);
        let (selection, style_hash) = render_identity(descriptor, query);
        let version = {
            let mut identity = blake3::Hasher::new();
            identity.update(&crate::cache::hashing::CACHE_SCHEMA_VERSION.to_le_bytes());
            identity.update(descriptor.revision.as_bytes());
            identity.update(request.target.scope.as_bytes());
            ContentVersion::from_bytes(*identity.finalize().as_bytes())
        };
        let coord = request.coord;
        let key = TileCacheKey::new(
            descriptor.id.clone(),
            version,
            coord.z,
            coord.x,
            coord.y,
            style_hash,
        );
        let online = matches!(pinned.mode, ReadMode::Online);
        let cached = self.cache.lookup(&key, online).await;
        span.record("cache_hit", cached.is_some());
        #[cfg(feature = "metrics")]
        if online {
            crate::metrics::record_tile_cache_lookup(coord.z, cached.is_some());
        }
        if let Some(tile) = cached {
            return Ok(TileOutcome::Present(tile.into_validated().await?));
        }
        let has_query = query.is_some();
        let requested_hash = query.and_then(|q| q.style_hash);
        self.flights
            .get_or_fill(&self.cache, key, pinned.generation(), online, || {
                let entry = pinned.entry.clone();
                let limits = self.limits();
                let style = style.cloned();
                async move {
                    let query = TileQuery {
                        style: style.as_ref(),
                        style_hash: requested_hash,
                        pixel_selection: selection,
                        ..Default::default()
                    };
                    let result = entry
                        .read(
                            coord,
                            (has_query || selection.is_some()).then_some(&query),
                            limits,
                        )
                        .await?;
                    check_output(&result).await?;
                    Ok(result)
                }
                .boxed()
            })
            // Keep the miss and admission state out of the future for a cache hit.
            .boxed()
            .await
    }
}

pub(super) fn render_identity(
    descriptor: &SourceDescriptor,
    query: Option<&TileQuery<'_>>,
) -> (Option<MosaicPixelSelection>, StyleHash) {
    let style = query.and_then(|q| q.style);
    let selection = descriptor
        .capabilities
        .pixel_selection
        .map(|s| effective_pixel_selection(query, s));
    let (size, format) = style.map_or((256, 0), |s| {
        use crate::raster::style::RasterOutputFormat::*;
        (
            s.tile_size(),
            match s.format() {
                Png => 0,
                Webp => 1,
                Jpeg => 2,
            },
        )
    });
    let render = canonical_render_hash(style, selection, size, 1, format);
    let style_hash = match query.and_then(|q| q.style_hash) {
        None => render,
        Some(hash) => {
            let mut h = blake3::Hasher::new();
            h.update(hash.as_bytes());
            h.update(render.as_bytes());
            StyleHash::from_bytes(*h.finalize().as_bytes())
        }
    };
    (selection, style_hash)
}

pub(super) async fn check_output(outcome: &TileOutcome) -> MaptileResult<()> {
    let Some(tile) = outcome.tile() else {
        return Ok(());
    };
    crate::transport::validate_tile_payload(tile).await
}
