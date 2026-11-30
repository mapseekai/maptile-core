//! Bounded PMTiles v3 reads for the tile sources.

use super::pmt_compression_to_encoding;
use crate::cache::ContentVersion;
use crate::error::{MaptileError, MaptileResult};
use crate::transport::{MAX_DECODED_TILE_BYTES, decode_with_limit, run_blocking};
use bytes::{Buf, Bytes};
use pmtiles::{AsyncBackend, Header, TileId};
use std::mem::{size_of, size_of_val};
use std::sync::Arc;
use std::time::Duration;

const HEADER_BYTES: usize = 127;
const INITIAL_BYTES: usize = 16_384;
const MAX_INDEX_BYTES: usize = 4 * 1024 * 1024;
const MAX_LEAF_DEPTH: usize = 6;
const MAX_SAMPLE_READS: usize = 1024;
pub(super) const IO_TIMEOUT: Duration = Duration::from_secs(10);

fn backend_error(error: pmtiles::PmtError) -> MaptileError {
    match error {
        pmtiles::PmtError::SourceModified => {
            MaptileError::VersionChanged("PMTiles object changed".into())
        }
        pmtiles::PmtError::Http(ref error) if error.is_timeout() => MaptileError::Deadline,
        pmtiles::PmtError::Http(ref error)
            if error.is_connect()
                || error
                    .status()
                    .is_some_and(|s| matches!(s.as_u16(), 502..=504)) =>
        {
            MaptileError::SourceUnavailable(error.to_string())
        }
        other => MaptileError::backend(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Stalled;
    impl AsyncBackend for Stalled {
        async fn read(&self, _: usize, _: usize) -> pmtiles::PmtResult<pmtiles::BackendResponse> {
            std::future::pending().await
        }
    }
    #[tokio::test(start_paused = true)]
    async fn stalled_open_returns_typed_deadline() {
        let open = Reader::open(Stalled, PmtDirectoryCache::default(), |_| {
            ContentVersion::new_generation()
        });
        assert!(matches!(open.await, Err(MaptileError::Deadline)));
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct Range {
    offset: u64,
    length: u64,
}

impl Range {
    fn read(header: &mut Bytes) -> Self {
        Self {
            offset: header.get_u64_le(),
            length: header.get_u64_le(),
        }
    }

    fn checked(self, limit: usize) -> MaptileResult<(usize, usize)> {
        if self.length > limit as u64 {
            return Err(MaptileError::PayloadTooLarge { limit });
        }
        let offset = usize::try_from(self.offset).map_err(|_| invalid_range())?;
        let length = self.length as usize;
        offset.checked_add(length).ok_or_else(invalid_range)?;
        Ok((offset, length))
    }

    fn entry(self, offset: u64, length: u32) -> MaptileResult<Self> {
        let length = u64::from(length);
        if offset
            .checked_add(length)
            .is_none_or(|end| end > self.length)
        {
            return Err(invalid_range());
        }
        Ok(Self {
            offset: self.offset.checked_add(offset).ok_or_else(invalid_range)?,
            length,
        })
    }
}

fn invalid_range() -> MaptileError {
    MaptileError::InvalidMetadata("PMTiles range is outside its archive section".into())
}

#[derive(Clone, Copy, Default)]
struct Entry {
    id: u64,
    offset: u64,
    length: u32,
    run: u32,
}

fn parse_directory(mut input: &[u8]) -> MaptileResult<Vec<Entry>> {
    fn varint(input: &mut &[u8]) -> MaptileResult<u64> {
        prost::encoding::decode_varint(input).map_err(MaptileError::backend)
    }
    let invalid = || MaptileError::InvalidMetadata("invalid PMTiles directory".into());
    let count = usize::try_from(varint(&mut input)?).map_err(|_| invalid())?;
    // Four varints per entry, and the expanded entries must fit the same budget.
    if count > input.len() / 4 || count > MAX_INDEX_BYTES / size_of::<Entry>() {
        return Err(invalid());
    }
    let mut entries = vec![Entry::default(); count];
    let mut id = 0u64;
    for (index, entry) in entries.iter_mut().enumerate() {
        let delta = varint(&mut input)?;
        if index != 0 && delta == 0 {
            return Err(invalid());
        }
        id = id.checked_add(delta).ok_or_else(invalid)?;
        entry.id = id;
    }
    for entry in &mut entries {
        entry.run = u32::try_from(varint(&mut input)?).map_err(|_| invalid())?;
        if entry.run != 0 {
            let last = entry
                .id
                .checked_add(u64::from(entry.run - 1))
                .ok_or_else(invalid)?;
            TileId::new(last).map_err(|_| invalid())?;
        }
    }
    for entry in &mut entries {
        entry.length = u32::try_from(varint(&mut input)?).map_err(|_| invalid())?;
    }
    let mut next_offset = None;
    for entry in &mut entries {
        entry.offset = match varint(&mut input)? {
            0 => next_offset.ok_or_else(invalid)?,
            value => value - 1,
        };
        next_offset = Some(
            entry
                .offset
                .checked_add(u64::from(entry.length))
                .ok_or_else(invalid)?,
        );
    }
    Ok(entries)
}

pub(super) struct Reader<B> {
    backend: B,
    version: Option<String>,
    pub(super) content_version: ContentVersion,
    pub(super) header: Header,
    metadata: Range,
    leaves: Range,
    tiles: Range,
    root: Box<[Entry]>,
    directories: PmtDirectoryCache,
}

/// Byte-weighted cache of decoded PMTiles leaf directories, shareable across archives.
/// Cloning this handle shares the existing entries and capacity target.
/// Each open reader retains its root separately. In-flight reads may also retain evicted leaves.
#[derive(Clone)]
pub struct PmtDirectoryCache {
    leaves: moka::future::Cache<(ContentVersion, Range), Arc<[Entry]>>,
}

impl PmtDirectoryCache {
    /// Set the shared leaf directory eviction target in bytes. Zero disables retention.
    /// Pending admissions can temporarily raise the resident weight above this target.
    #[must_use]
    pub fn new(max_bytes: u64) -> Self {
        Self {
            leaves: moka::future::Cache::builder()
                .max_capacity(max_bytes)
                .weigher(|_: &(ContentVersion, Range), entries: &Arc<[Entry]>| {
                    // Directory parsing bounds the allocation to MAX_INDEX_BYTES.
                    (size_of_val(entries.as_ref()) + size_of::<(ContentVersion, Range)>() + 128)
                        as u32
                })
                .build(),
        }
    }

    /// Estimated resident weight in bytes as of the most recent cache maintenance.
    #[must_use]
    pub fn weighted_size(&self) -> u64 {
        self.leaves.weighted_size()
    }

    /// Apply pending admissions and evictions before sampling the weight.
    pub async fn run_pending_tasks(&self) {
        self.leaves.run_pending_tasks().await;
    }
}

impl Default for PmtDirectoryCache {
    fn default() -> Self {
        Self::new(16 * 1024 * 1024)
    }
}

impl std::fmt::Debug for PmtDirectoryCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PmtDirectoryCache")
            .field("weighted_size", &self.weighted_size())
            .finish_non_exhaustive()
    }
}

impl<B: AsyncBackend + Send + Sync> Reader<B> {
    pub(super) async fn open(
        backend: B,
        directories: PmtDirectoryCache,
        identify: impl FnOnce(Option<&str>) -> ContentVersion,
    ) -> MaptileResult<Self> {
        let initial = tokio::time::timeout(IO_TIMEOUT, backend.read(0, INITIAL_BYTES))
            .await
            .map_err(|_| MaptileError::Deadline)?
            .map_err(backend_error)?;
        if initial.bytes.len() < HEADER_BYTES {
            return Err(invalid_range());
        }
        let mut fields = initial.bytes.slice(..HEADER_BYTES);
        let header = Header::try_from_bytes(fields.clone()).map_err(MaptileError::backend)?;
        if header.spec_version() != 3 {
            return Err(MaptileError::InvalidMetadata(
                "unsupported PMTiles version".into(),
            ));
        }
        fields.advance(8);
        let (offset, length) = Range::read(&mut fields).checked(INITIAL_BYTES)?;
        if offset < HEADER_BYTES || offset + length > initial.bytes.len().min(INITIAL_BYTES) {
            return Err(invalid_range());
        }
        let metadata = Range::read(&mut fields);
        let leaves = Range::read(&mut fields);
        let tiles = Range::read(&mut fields);
        let root = initial.bytes.slice(offset..offset + length);
        let encoding = pmt_compression_to_encoding(header.internal_compression())?;
        let root = run_blocking(move || {
            parse_directory(&decode_with_limit(&root, encoding, MAX_INDEX_BYTES)?)
        })
        .await?;
        Ok(Self {
            backend,
            content_version: identify(initial.data_version_string.as_deref()),
            version: initial.data_version_string,
            header,
            metadata,
            leaves,
            tiles,
            root: root.into_boxed_slice(),
            directories,
        })
    }

    async fn read(&self, range: Range, limit: usize) -> MaptileResult<Bytes> {
        let (offset, length) = range.checked(limit)?;
        if length == 0 {
            return Ok(Bytes::new());
        }
        let response = tokio::time::timeout(IO_TIMEOUT, self.backend.read_exact(offset, length))
            .await
            .map_err(|_| MaptileError::Deadline)?
            .map_err(backend_error)?;
        if self.version.is_some() && self.version != response.data_version_string {
            return Err(MaptileError::VersionChanged(
                "PMTiles object changed".into(),
            ));
        }
        Ok(response.bytes)
    }

    async fn leaf(&self, entry: Entry) -> MaptileResult<Arc<[Entry]>> {
        let range = self.leaves.entry(entry.offset, entry.length)?;
        self.directories
            .leaves
            .try_get_with_by_ref(&(self.content_version, range), async {
                let raw = self.read(range, MAX_INDEX_BYTES).await?;
                let encoding = pmt_compression_to_encoding(self.header.internal_compression())?;
                run_blocking(move || {
                    parse_directory(&decode_with_limit(&raw, encoding, MAX_INDEX_BYTES)?)
                        .map(Arc::from)
                })
                .await
            })
            .await
            .map_err(|error| (*error).clone())
    }

    async fn tile(&self, entry: Entry) -> MaptileResult<Bytes> {
        self.read(
            self.tiles.entry(entry.offset, entry.length)?,
            MAX_DECODED_TILE_BYTES,
        )
        .await
    }

    pub(super) async fn get_tile(&self, id: impl Into<TileId>) -> MaptileResult<Option<Bytes>> {
        let id = id.into().value();
        tokio::time::timeout(IO_TIMEOUT, async {
            let lookup = |directory: &[Entry]| {
                let end = directory.partition_point(|entry| entry.id <= id);
                end.checked_sub(1).map(|i| directory[i])
            };
            let mut next = lookup(&self.root);
            for depth in 0..=MAX_LEAF_DEPTH {
                let Some(entry) = next else {
                    return Ok(None);
                };
                if entry.run != 0 {
                    return if id - entry.id < u64::from(entry.run) {
                        self.tile(entry).await.map(Some)
                    } else {
                        Ok(None)
                    };
                }
                if depth == MAX_LEAF_DEPTH {
                    break;
                }
                next = lookup(self.leaf(entry).await?.as_ref());
            }
            Err(MaptileError::InvalidMetadata(
                "PMTiles leaf directory depth exceeded".into(),
            ))
        })
        .await
        .map_err(|_| MaptileError::Deadline)?
    }

    pub(super) async fn sample_tile(&self) -> MaptileResult<Bytes> {
        let mut stack = vec![(None::<Arc<[Entry]>>, 0)];
        for _ in 0..MAX_SAMPLE_READS {
            let Some((leaf, next)) = stack.last_mut() else {
                break;
            };
            let directory = leaf.as_deref().unwrap_or(&self.root);
            let Some(entry) = directory.get(*next).copied() else {
                stack.pop();
                continue;
            };
            *next += 1;
            if entry.run != 0 {
                let bytes = self.tile(entry).await?;
                if !bytes.is_empty() {
                    return Ok(bytes);
                }
            } else if stack.len() <= MAX_LEAF_DEPTH {
                stack.push((Some(self.leaf(entry).await?), 0));
            }
        }
        Err(MaptileError::InvalidMetadata(
            "archive has no non-empty tile within directory inspection limit".into(),
        ))
    }

    pub(super) async fn metadata(
        &self,
    ) -> MaptileResult<serde_json::Map<String, serde_json::Value>> {
        let raw = tokio::time::timeout(IO_TIMEOUT, self.read(self.metadata, MAX_INDEX_BYTES))
            .await
            .map_err(|_| MaptileError::Deadline)??;
        let encoding = pmt_compression_to_encoding(self.header.internal_compression())?;
        run_blocking(move || {
            let decoded = decode_with_limit(&raw, encoding, MAX_INDEX_BYTES)?;
            serde_json::from_slice(&decoded).map_err(MaptileError::from)
        })
        .await
    }
}
