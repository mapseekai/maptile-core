use async_trait::async_trait;
use bytes::Bytes;
use maptile_core::cache::{ContentVersion, TileCache};
use maptile_core::control::{CatalogService, TileDriver};
use maptile_core::error::MaptileResult;
use maptile_core::service::{
    ReadTarget, TileLayer, TileOutcome, TileService, TileStack, ValidatedTileRequest,
};
use maptile_core::sources::{TileCoord, TileQuery, TileResponse, TileSource};
use maptile_core::sources::{TileEncoding, TileFormat, TileInfo};
use std::sync::Arc;
use tilejson::{TileJSON, tilejson};

struct MockSource {
    id: String,
    revision: ContentVersion,
    body: Bytes,
    tj: TileJSON,
    encoding: TileEncoding,
    coordinate_payload: bool,
    missing_x: Option<u32>,
}

impl MockSource {
    fn new(id: &str, body: &[u8]) -> Self {
        Self {
            id: id.to_string(),
            revision: ContentVersion::new_generation(),
            body: Bytes::copy_from_slice(body),
            tj: tilejson! { tiles: vec![] },
            encoding: TileEncoding::Uncompressed,
            coordinate_payload: false,
            missing_x: None,
        }
    }
}

#[async_trait]
impl TileSource for MockSource {
    fn id(&self) -> &str {
        &self.id
    }
    fn tilejson(&self) -> &TileJSON {
        &self.tj
    }
    fn tile_info(&self) -> TileInfo {
        TileInfo {
            format: TileFormat::Mvt,
            encoding: self.encoding,
        }
    }
    fn content_version(&self) -> ContentVersion {
        self.revision
    }
    fn native_batch(&self) -> bool {
        true
    }
    fn consistent_export(&self) -> bool {
        true
    }
    async fn get_tile(
        &self,
        xyz: TileCoord,
        _query: Option<&TileQuery<'_>>,
    ) -> MaptileResult<TileResponse> {
        tokio::task::yield_now().await;
        if self.missing_x == Some(xyz.x) {
            return Err(maptile_core::error::MaptileError::TileNotFound(
                xyz.z, xyz.x, xyz.y,
            ));
        }
        Ok(TileResponse {
            data: if self.coordinate_payload {
                Bytes::from(format!("{}/{}/{}", xyz.z, xyz.x, xyz.y))
            } else {
                self.body.clone()
            },
            info: self.tile_info(),
            last_modified: None,
        })
    }
}

struct PassThrough;

#[async_trait]
impl TileLayer for PassThrough {
    async fn read(
        &self,
        _: &ValidatedTileRequest<'_>,
        next: TileService<'_>,
    ) -> MaptileResult<TileOutcome> {
        next.read().await
    }
}

fn catalog(source: Arc<dyn TileDriver>) -> Arc<CatalogService> {
    let service = Arc::new(CatalogService::new(TileCache::new(1, None, None).unwrap()));
    let mut update = service.catalog().update();
    update.put(source).unwrap();
    service.catalog().publish(update).unwrap();
    service
}

#[tokio::test]
async fn batch_default_export_distinguishes_missing_from_empty_mvt() {
    let mut source = MockSource::new("roads", b"");
    source.missing_x = Some(0);
    let coords = [
        TileCoord { z: 1, x: 0, y: 0 },
        TileCoord { z: 1, x: 1, y: 0 },
    ];
    let dense = source.read_tile_batch(&coords, None).await.unwrap();
    assert_eq!(dense.len(), 2);
    assert!(dense.iter().all(|tile| tile.data.is_empty()));

    let service = catalog(Arc::new(source));
    let target = ReadTarget::new("roads", "public");
    for stack in [
        TileStack::builder(service.clone()).build(),
        TileStack::builder(service).layer(PassThrough).build(),
    ] {
        let page = stack
            .begin_export(target)
            .unwrap()
            .read_page(&coords)
            .await
            .unwrap();
        assert_eq!(page.consumed, 2);
        let singles = [
            stack.read(target.at(coords[0])).await.unwrap(),
            stack.read(target.at(coords[1])).await.unwrap(),
        ];
        for rows in [singles.as_slice(), page.tiles.as_slice()] {
            assert!(
                matches!(rows, [TileOutcome::NoTile, TileOutcome::Present(tile)] if tile.data.is_empty()),
                "expected [NoTile, Present(empty)], got {rows:?}"
            );
        }
    }
}

#[tokio::test]
async fn batch_slots_keep_missing_positions_across_decoded_byte_limit() {
    use maptile_core::sources::MAX_TILE_BATCH_BYTES;

    let body = vec![1; MAX_TILE_BATCH_BYTES];
    let gzip = maptile_core::transport::encode_as(&body, TileEncoding::Gzip).unwrap();
    let mut source = MockSource::new("compressed", &gzip);
    source.encoding = TileEncoding::Gzip;
    source.missing_x = Some(1);
    let missing = TileCoord { z: 1, x: 1, y: 0 };
    let present = TileCoord { z: 1, x: 0, y: 0 };
    let coords = [missing, missing, present, missing];
    let stack = TileStack::builder(catalog(Arc::new(source))).build();
    let target = ReadTarget::new("compressed", "public");
    let (first, cursor) = stack.read_export_page(target, &coords, None).await.unwrap();
    assert_eq!(first.consumed, 3);
    assert!(matches!(
        first.tiles.as_slice(),
        [TileOutcome::NoTile, TileOutcome::NoTile, TileOutcome::Present(tile)]
            if tile.info.encoding == TileEncoding::Uncompressed && tile.data == body
    ));
    let cursor = cursor.unwrap();
    assert_eq!(cursor.position(), 3);
    let (last, next) = stack
        .read_export_page(target, &coords, Some(&cursor))
        .await
        .unwrap();
    assert_eq!(last.consumed, 1);
    assert!(matches!(last.tiles.as_slice(), [TileOutcome::NoTile]));
    assert!(next.is_none());
}

#[tokio::test]
async fn batch_slots_are_isolated_across_interleaved_reads_at_the_limit() {
    use maptile_core::sources::MAX_TILE_BATCH_COORDS;

    let mut source = MockSource::new("roads", b"");
    source.missing_x = Some(0);
    let missing = TileCoord { z: 1, x: 0, y: 0 };
    let present = TileCoord { z: 1, x: 1, y: 0 };
    let mut coords = [present; MAX_TILE_BATCH_COORDS];
    coords[MAX_TILE_BATCH_COORDS - 1] = missing;
    let reversed = [missing, present];
    let (full, pair) = tokio::join!(
        source.read_tile_batch_slots(&coords, None),
        source.read_tile_batch_slots(&reversed, None),
    );
    let full = full.unwrap();
    assert_eq!(full.len(), coords.len());
    assert!(full[..coords.len() - 1].iter().all(Option::is_some));
    assert!(full[coords.len() - 1].is_none());
    assert!(matches!(pair.unwrap().as_slice(), [None, Some(_)]));
}

#[tokio::test]
async fn batch_slots_respect_a_legacy_override_that_reads_another_source() {
    struct Legacy(MockSource);

    #[async_trait]
    impl TileSource for Legacy {
        fn id(&self) -> &str {
            "legacy"
        }
        fn tilejson(&self) -> &TileJSON {
            self.0.tilejson()
        }
        fn tile_info(&self) -> TileInfo {
            self.0.tile_info()
        }
        fn content_version(&self) -> ContentVersion {
            self.0.content_version()
        }
        fn native_batch(&self) -> bool {
            true
        }
        async fn get_tile(
            &self,
            _: TileCoord,
            _: Option<&TileQuery<'_>>,
        ) -> MaptileResult<TileResponse> {
            panic!("a native batch must not trigger point reads")
        }
        async fn read_tile_batch(
            &self,
            coords: &[TileCoord],
            query: Option<&TileQuery<'_>>,
        ) -> MaptileResult<Vec<TileResponse>> {
            self.0.read_tile_batch(coords, query).await
        }
    }

    let mut inner = MockSource::new("legacy", b"");
    inner.missing_x = Some(0);
    let stack = TileStack::builder(catalog(Arc::new(Legacy(inner)))).build();
    let page = stack
        .read_batch(
            ReadTarget::new("legacy", "public"),
            &[TileCoord { z: 0, x: 0, y: 0 }],
        )
        .await
        .unwrap();
    assert!(matches!(page.tiles.as_slice(), [TileOutcome::Present(tile)] if tile.data.is_empty()));
}

#[tokio::test]
async fn batch_default_preserves_coordinate_order_and_decodes_payloads() {
    let mut source = MockSource::new("batch", b"");
    source.coordinate_payload = true;
    let coords = [
        TileCoord { z: 2, x: 3, y: 1 },
        TileCoord { z: 2, x: 0, y: 2 },
    ];
    let tiles = source.read_tile_batch(&coords, None).await.unwrap();
    assert_eq!(tiles[0].data.as_ref(), b"2/3/1");
    assert_eq!(tiles[1].data.as_ref(), b"2/0/2");
    let gzip = maptile_core::transport::encode_as(b"hello", TileEncoding::Gzip).unwrap();
    let mut source = MockSource::new("gzip", &gzip);
    source.encoding = TileEncoding::Gzip;
    let tiles = source.read_tile_batch(&coords, None).await.unwrap();
    assert_eq!(tiles[0].data.as_ref(), b"hello");
    assert_eq!(tiles[0].info.encoding, TileEncoding::Uncompressed);
}

#[tokio::test]
async fn batch_default_keeps_missing_compressed_tiles_empty_and_in_position() {
    let gzip = maptile_core::transport::encode_as(b"present", TileEncoding::Gzip).unwrap();
    let mut source = MockSource::new("sparse-gzip", &gzip);
    source.encoding = TileEncoding::Gzip;
    source.missing_x = Some(1);
    let coords = [
        TileCoord { z: 2, x: 0, y: 0 },
        TileCoord { z: 2, x: 1, y: 0 },
        TileCoord { z: 2, x: 2, y: 0 },
    ];
    let tiles = source.read_tile_batch(&coords, None).await.unwrap();
    assert_eq!(tiles.len(), 3);
    assert_eq!(tiles[0].data.as_ref(), b"present");
    assert!(tiles[1].data.is_empty());
    assert_eq!(tiles[2].data.as_ref(), b"present");
    assert!(
        tiles
            .iter()
            .all(|tile| tile.info.encoding == TileEncoding::Uncompressed)
    );
}

#[tokio::test]
async fn batch_default_returns_a_bounded_prefix_and_can_resume() {
    let source = MockSource::new("large", &vec![7; 5 * 1024 * 1024]);
    let coords = [TileCoord { z: 0, x: 0, y: 0 }; 3];
    let first = source.read_tile_batch(&coords, None).await.unwrap();
    assert_eq!(first.len(), 2);
    let second = source
        .read_tile_batch(&coords[first.len()..], None)
        .await
        .unwrap();
    assert_eq!(second.len(), 1);
    assert!(source.read_tile_batch(&[], None).await.unwrap().is_empty());
    assert!(
        source
            .read_tile_batch(&vec![coords[0]; 129], None)
            .await
            .is_err()
    );
}

#[test]
fn capability_defaults_are_false() {
    let src = MockSource::new("m", b"x");
    assert!(!src.supports_url_query());
    assert!(!src.supports_filter());
    assert!(!src.supports_raster_coverage());
    assert!(!src.supports_raster_point());
}

#[tokio::test]
async fn unsupported_raster_capabilities_are_invalid_requests() {
    use maptile_core::error::MaptileError;
    use maptile_core::sources::RasterPointQuery;

    let source = MockSource::new("vector", b"tile");
    assert!(matches!(
        source.raster_coverage(None).await,
        Err(MaptileError::InvalidRequest(_))
    ));
    assert!(matches!(
        source
            .query_raster_point(&RasterPointQuery {
                x: 0.0,
                y: 0.0,
                coord_crs: "EPSG:4326".into(),
                bidx: vec![],
            })
            .await,
        Err(MaptileError::InvalidRequest(_))
    ));
}

#[test]
fn descriptor_uses_the_revision_provided_by_the_open_source() {
    let mut source = MockSource::new("same-id", b"old");
    let reopened = MockSource::new("same-id", b"new");
    let revision = source.content_version();
    assert_eq!(source.descriptor().revision, revision);
    assert_ne!(reopened.descriptor().revision, revision);

    source.revision = ContentVersion::from_input(source.id.as_bytes());
    assert_eq!(source.descriptor().revision, source.revision);
}

#[test]
fn content_version_uses_input_bytes() {
    use maptile_core::cache::ContentVersion;
    // Sanity for the (path, mtime, size) override pattern used by mbtiles:
    // the helper must fingerprint each byte difference distinctly.
    let a = ContentVersion::from_input(
        b"file:///a.mbtiles\0\x05\x00\x00\x00\x00\x00\x00\x00\x64\x00\x00\x00\x00\x00\x00\x00",
    );
    let b = ContentVersion::from_input(
        b"file:///a.mbtiles\0\x06\x00\x00\x00\x00\x00\x00\x00\x64\x00\x00\x00\x00\x00\x00\x00",
    );
    let c = ContentVersion::from_input(
        b"file:///b.mbtiles\0\x05\x00\x00\x00\x00\x00\x00\x00\x64\x00\x00\x00\x00\x00\x00\x00",
    );
    assert_ne!(a, b, "same path different mtime should differ");
    assert_ne!(a, c, "different path same mtime should differ");
}
