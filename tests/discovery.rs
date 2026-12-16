//! End-to-end wiring: a fixture directory laid out per the
//! discovery convention is consumed by [`discovery::scan`] and the resulting
//! report drives [`LocalStyleStore`].

use maptile_core::discovery::{self, DiscoveredSourceKind};
use maptile_core::error::{ErrorKind, MaptileError};
use maptile_core::styles::{self, LocalStyleStore, StyleStore};
use std::fs;
#[cfg(unix)]
use std::io;
use std::path::Path;

fn write(p: &Path, b: &[u8]) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, b).unwrap();
}

#[tokio::test]
async fn discovery_layout_drives_all_stores() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();

    // Tile sources
    write(&root.join("planet.pmtiles"), b"PMHEADER");

    // One style
    write(
        &root.join("styles/bright/style.json"),
        br#"{
          "version": 8,
          "name": "Bright",
          "glyphs": "/fonts/{fontstack}/{range}.pbf",
          "sprite": "/styles/bright/sprite",
          "sources": {
            "osm": { "type": "vector", "url": "/data/planet.json" }
          },
          "layers": []
        }"#,
    );

    let report = discovery::scan(root).expect("scan ok");

    assert_eq!(report.sources.len(), 1);
    assert_eq!(report.sources[0].kind, DiscoveredSourceKind::PmTiles);
    assert_eq!(report.styles.len(), 1);
    assert_eq!(report.styles[0].id, "bright");

    // Style store driven by discovery output.
    let style_store = LocalStyleStore::new::<_, &str>(
        report
            .styles
            .iter()
            .map(|s| (s.id.as_str(), s.path.clone())),
    )
    .unwrap();
    let bright = style_store.get("bright").await.unwrap();
    assert_eq!(bright.name, "Bright");

    let rewritten = styles::rewrite_urls(&bright.value, "https://maptile.local", "");
    assert_eq!(
        rewritten["sources"]["osm"]["url"],
        serde_json::json!("https://maptile.local/data/planet.json")
    );
    assert_eq!(
        rewritten["sprite"],
        serde_json::json!("https://maptile.local/styles/bright/sprite")
    );

    // Catalog snapshot uses the same store.
    let infos = styles::snapshot(&style_store, Some("https://maptile.local"), "")
        .await
        .unwrap();
    assert_eq!(infos.len(), 1);
    assert_eq!(infos[0].id, "bright");
    assert_eq!(
        infos[0].url.as_deref(),
        Some("https://maptile.local/styles/bright/style.json")
    );
}

#[tokio::test]
async fn missing_root_keeps_config_error() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("missing");
    let expected = format!("discovery root does not exist: {}", root.display());

    for error in [
        discovery::scan(&root).unwrap_err(),
        discovery::scan_async(&root).await.unwrap_err(),
    ] {
        assert_eq!(error.kind(), ErrorKind::InvalidInput);
        assert!(matches!(&error, MaptileError::Config(message) if message == &expected));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn denied_root_and_descendant_preserve_io_cause() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let blocked = tmp.path().join("blocked");
    let root = blocked.join("existing");
    fs::create_dir_all(&root).unwrap();
    let permissions = fs::metadata(&blocked).unwrap().permissions();
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000)).unwrap();

    let probe = fs::metadata(&root);
    let results = [
        discovery::scan(&root),
        discovery::scan_async(&root).await,
        discovery::scan(tmp.path()),
        discovery::scan_async(tmp.path()).await,
    ];
    fs::set_permissions(&blocked, permissions).unwrap();

    let Err(expected) = probe else {
        eprintln!(
            "Skipping permission assertions: the test runner can traverse a mode-000 directory"
        );
        return;
    };
    assert_eq!(expected.kind(), io::ErrorKind::PermissionDenied);
    for result in results {
        assert_os_error(result.unwrap_err(), &expected);
    }
}

#[cfg(unix)]
#[test]
fn dangling_descendant_preserves_io_not_found() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let link = tmp.path().join("dangling");
    symlink("missing", &link).unwrap();
    let expected = fs::metadata(&link).unwrap_err();
    assert_eq!(expected.kind(), io::ErrorKind::NotFound);
    assert_os_error(discovery::scan(tmp.path()).unwrap_err(), &expected);
}

#[cfg(unix)]
#[test]
fn symlink_cycle_keeps_walk_context() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let cycle = tmp.path().join("cycle");
    symlink(tmp.path(), &cycle).unwrap();
    let error = discovery::scan(tmp.path()).unwrap_err();
    let prefix = format!("walkdir failed under {}:", tmp.path().display());
    let cycle = cycle.display().to_string();
    assert!(matches!(&error, MaptileError::Config(message)
        if message.starts_with(&prefix)
            && message.contains(&cycle)
            && message.to_ascii_lowercase().contains("file system loop")));
}

#[cfg(unix)]
fn assert_os_error(error: MaptileError, expected: &io::Error) {
    use std::error::Error as _;

    assert_eq!(error.kind(), ErrorKind::Backend, "{error}");
    let MaptileError::Io(cause) = error else {
        panic!("expected a discovery I/O error, got {error:?}");
    };
    assert_eq!(cause.kind(), expected.kind());
    let os_cause = cause
        .source()
        .and_then(|cause| cause.downcast_ref::<io::Error>())
        .unwrap_or(&cause);
    assert_eq!(os_cause.raw_os_error(), expected.raw_os_error());
}
