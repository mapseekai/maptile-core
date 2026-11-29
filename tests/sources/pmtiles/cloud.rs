#![cfg(feature = "cloud")]

use maptile_core::sources::pmtiles::{
    CloudPmtilesSource, PmtDirectoryCache, PmtilesConfig, is_cloud_url,
};
use maptile_core::sources::{TileCoord, TileFormat, TileSource};

const FIXTURE_PATH: &str = "tests/fixtures/sample.pmtiles";

#[path = "../../common/pmtiles.rs"]
mod fixture;

#[tokio::test]
async fn shared_budget_isolates_stores_with_identical_urls_and_etags() {
    use object_store::{ObjectStoreExt, memory::InMemory, path::Path};
    use std::sync::Arc;

    let cache = PmtDirectoryCache::default();
    let key = Path::from("map.pmtiles");
    let cfg = PmtilesConfig {
        id: "map".into(),
        path: "s3://bucket/map.pmtiles".into(),
        serve_as: None,
        description: None,
    };
    let mut validators = Vec::new();
    for first in [0, 1] {
        let store = Arc::new(InMemory::new());
        let put = store
            .put(&key, fixture::leaf_archive(first).into())
            .await
            .unwrap();
        validators.push(put.e_tag.unwrap());
        let source =
            CloudPmtilesSource::open_with_store_and_cache(cfg.clone(), store, cache.clone())
                .await
                .unwrap();
        let tile = source.get_tile(fixture::coord(4_999), None).await.unwrap();
        assert_eq!(tile.data.as_ref(), (4_999 - first).to_le_bytes());
    }
    assert_eq!(validators[0], validators[1]);
}

#[test]
fn is_cloud_url_classifies_correctly() {
    assert!(is_cloud_url("s3://bucket/key"));
    assert!(is_cloud_url("s3a://bucket/key"));
    assert!(is_cloud_url("az://account/container/key"));
    assert!(is_cloud_url("gs://bucket/key"));
    assert!(!is_cloud_url("http://host/path"));
    assert!(!is_cloud_url("/local/path"));
}

#[tokio::test]
async fn open_and_get_tile_via_localfs_object_store() {
    use object_store::local::LocalFileSystem;
    use std::sync::Arc;

    assert!(
        std::path::Path::new(FIXTURE_PATH).exists(),
        "Run pmtiles_local first to generate {FIXTURE_PATH}"
    );

    let store = Arc::new(LocalFileSystem::new()) as Arc<dyn object_store::ObjectStore>;
    let abs = std::fs::canonicalize(FIXTURE_PATH).unwrap();
    let cfg = PmtilesConfig {
        id: "c".into(),
        path: format!("file://{}", abs.display()),
        serve_as: None,
        description: None,
    };
    let src = CloudPmtilesSource::open_with_store(cfg, store)
        .await
        .expect("open");
    assert_eq!(src.id(), "c");
    assert_eq!(src.tile_info().format, TileFormat::Mvt);
    let resp = src
        .get_tile(TileCoord { z: 0, x: 0, y: 0 }, None)
        .await
        .unwrap();
    assert!(!resp.data.is_empty());
}
