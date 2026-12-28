//! Batched tile reads and cursor-based export sessions.

use super::{
    ReadMode, ReadTarget, TileStack, ValidatedTileRequest, bounded,
    engine::{check_output, render_identity},
};
use crate::{
    cache::ContentVersion,
    control::CatalogEntry,
    core::response::TileOutcome,
    error::{MaptileError, MaptileResult},
    sources::{MAX_TILE_BATCH_BYTES, MAX_TILE_BATCH_COORDS, TileCoord, validate_tile_request},
};

impl TileStack {
    /// Read a batch of tiles for `coords` within a single pinned snapshot generation.
    ///
    /// # Errors
    ///
    /// Returns validation, missing-source, or backend errors from the underlying read path.
    pub async fn read_batch(
        &self,
        target: ReadTarget<'_>,
        coords: &[TileCoord],
    ) -> MaptileResult<BatchPage> {
        self.session(target, ReadMode::Online)?
            .read_page(coords)
            .await
    }

    /// Pin the entry and every transitive source across pages. Mutable drivers must opt in.
    /// Fallback pages reuse cached tiles and refresh their idle time on a hit.
    /// A miss fills the cache only if an online request also waits for that tile.
    pub fn begin_export<'a>(&self, target: ReadTarget<'a>) -> MaptileResult<ExportSession<'a>> {
        self.session(target, ReadMode::Export)
    }

    /// Resume a caller-owned, stable coordinate sequence after a process or request boundary.
    /// The caller authenticates every request and retains the same layer configuration and order.
    pub async fn read_export_page(
        &self,
        target: ReadTarget<'_>,
        coords: &[TileCoord],
        cursor: Option<&ExportCursor>,
    ) -> MaptileResult<(BatchPage, Option<ExportCursor>)> {
        let session = self.begin_export(target)?;
        let descriptor = session.entry.descriptor();
        let (_, render) = render_identity(descriptor, target.query);
        let mut hash = blake3::Hasher::new();
        hash.update(descriptor.revision.as_bytes());
        hash.update(render.as_bytes());
        serde_json::to_writer(
            &mut hash,
            &(
                descriptor.id.as_ref(),
                target.scope,
                target.query.and_then(|q| q.filter),
                target.query.and_then(|q| q.url_query),
                target.query.and_then(|q| q.bbox),
            ),
        )
        .map_err(MaptileError::backend)?;
        let revision = *hash.finalize().as_bytes();
        if cursor.is_some_and(|c| c.revision != revision) {
            return Err(MaptileError::VersionChanged(descriptor.id.to_string()));
        }
        let start = cursor.map_or(0, |c| c.position);
        let rest = coords.get(start..).ok_or_else(|| {
            MaptileError::InvalidRequest("export cursor exceeds coordinate sequence".into())
        })?;
        let page = session
            .read_page(&rest[..rest.len().min(MAX_TILE_BATCH_COORDS)])
            .await?;
        let position = start + page.consumed;
        Ok((
            page,
            (position < coords.len()).then_some(ExportCursor { revision, position }),
        ))
    }

    fn session<'a>(
        &self,
        target: ReadTarget<'a>,
        mode: ReadMode,
    ) -> MaptileResult<ExportSession<'a>> {
        validate_tile_request(&[], target.query)?;
        let snapshot = self.engine.catalog().snapshot();
        let entry = snapshot.entry(target.source, self.engine.limits())?;
        let descriptor = entry.descriptor();
        descriptor.validate_query(target.query)?;
        if matches!(mode, ReadMode::Export) && !descriptor.capabilities.consistent_export {
            return Err(MaptileError::Unsupported(format!(
                "{} cannot pin its data for export",
                descriptor.id
            )));
        }
        Ok(ExportSession {
            stack: self.clone(),
            mode,
            target,
            generation: snapshot.generation(),
            entry,
        })
    }
}

/// Bounded slice of tile outcomes returned by a batch or export read.
#[derive(Clone, Debug)]
pub struct BatchPage {
    /// Tile outcomes aligned positionally with the consumed coordinate prefix.
    pub tiles: Vec<TileOutcome>,
    /// Number of leading coordinates processed to produce `tiles`.
    pub consumed: usize,
}

/// Resumption token binding a sequential [`TileStack::read_export_page`] walk to one immutable revision.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ExportCursor {
    revision: [u8; 32],
    position: usize,
}

impl ExportCursor {
    /// Zero-based index of the next unread coordinate in the caller's sequence.
    #[must_use]
    pub fn position(&self) -> usize {
        self.position
    }
}

/// Export session pinned to the target entry and its catalog generation.
///
/// Debug output includes only the generation, omitting the source, scope and query.
pub struct ExportSession<'a> {
    stack: TileStack,
    mode: ReadMode,
    target: ReadTarget<'a>,
    generation: u64,
    entry: CatalogEntry,
}

impl std::fmt::Debug for ExportSession<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExportSession")
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

impl ExportSession<'_> {
    /// Content revision of the pinned source entry.
    #[must_use]
    pub fn revision(&self) -> ContentVersion {
        self.entry.descriptor().revision
    }

    /// Catalog generation pinned when this export session opened.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Read one bounded page of `coords` from the pinned entry.
    ///
    /// # Errors
    ///
    /// Returns cancellation, deadline, validation, or source read errors.
    pub async fn read_page(&self, coords: &[TileCoord]) -> MaptileResult<BatchPage> {
        bounded(self.target, &self.entry, self.read_page_inner(coords)).await
    }

    async fn read_page_inner(&self, coords: &[TileCoord]) -> MaptileResult<BatchPage> {
        validate_tile_request(coords, self.target.query)?;
        if self.stack.layers.is_empty()
            && let CatalogEntry::Source(slot) = &self.entry
            && slot.descriptor().capabilities.batch
            && let Some(rows) = slot.read_batch(coords, self.target.query).await?
        {
            if rows.len() > coords.len() || (!coords.is_empty() && rows.is_empty()) {
                return Err(MaptileError::InvalidMetadata(
                    "invalid accelerated batch length".into(),
                ));
            }
            let mut tiles = Vec::with_capacity(rows.len());
            let mut bytes = 0;
            for row in rows {
                let outcome = row.map_or(TileOutcome::NoTile, TileOutcome::Present);
                check_output(&outcome).await?;
                bytes += outcome.tile().map_or(0, |t| t.data.len());
                tiles.push(outcome);
                if bytes >= MAX_TILE_BATCH_BYTES {
                    break;
                }
            }
            return Ok(BatchPage {
                consumed: tiles.len(),
                tiles,
            });
        }
        let mut tiles = Vec::with_capacity(coords.len());
        let mut bytes = 0;
        let source_id = &self.entry.descriptor().id;
        for &coord in coords {
            let pinned = ValidatedTileRequest {
                request: ReadTarget {
                    source: source_id,
                    ..self.target
                }
                .at(coord),
                mode: self.mode,
                generation: self.generation,
                entry: &self.entry,
            };
            let outcome = self.stack.read_pinned(&pinned).await?;
            bytes += outcome.tile().map_or(0, |t| t.data.len());
            tiles.push(outcome);
            if bytes >= MAX_TILE_BATCH_BYTES {
                break;
            }
        }
        Ok(BatchPage {
            consumed: tiles.len(),
            tiles,
        })
    }
}
