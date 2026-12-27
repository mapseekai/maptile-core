//! Integration tests for `HttpPmtilesSource`.
//!
//! Serve real byte ranges from an in-process HTTP server.

use maptile_core::sources::pmtiles::{HttpPmtilesSource, PmtDirectoryCache, PmtilesConfig};
use maptile_core::sources::{TileCoord, TileFormat, TileSource};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

const FIXTURE_PATH: &str = "tests/fixtures/sample.pmtiles";
const STRONG_ETAG: &str = "ETag: \"fixture-v1\"\r\n";

#[path = "../../common/pmtiles.rs"]
mod fixture;

/// Start a minimal HTTP/1.1 server that serves a single static byte slice.
/// Every `GET` request with a `Range: bytes=X-Y` header receives a `206`
/// response with the requested slice.  Requests without a Range header get
/// the full body with status `200`.  The server shuts down when `shutdown_tx`
/// is dropped.
async fn start_range_server(
    data: Arc<Vec<u8>>,
    unavailable: Arc<AtomicBool>,
    content_encoding: Arc<Mutex<&'static str>>,
    etag_header: &'static str,
) -> (u16, tokio::sync::oneshot::Sender<()>, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut shutdown_rx => break,
                res = listener.accept() => {
                    let (stream, _) = res.unwrap();
                    count.fetch_add(1, Ordering::Relaxed);
                    let data = data.clone();
                    let content_encoding = *content_encoding.lock().unwrap();
                    tokio::spawn(handle_connection(
                        stream, data, unavailable.load(Ordering::Acquire), content_encoding, etag_header,
                    ));
                }
            }
        }
    });

    (port, shutdown_tx, requests)
}

async fn handle_connection(
    stream: tokio::net::TcpStream,
    data: Arc<Vec<u8>>,
    unavailable: bool,
    content_encoding: &str,
    etag_header: &str,
) {
    let (reader, mut writer) = stream.into_split();
    let mut buf_reader = BufReader::new(reader);

    // Read request headers until blank line.
    let mut range_header: Option<String> = None;
    let mut accept_encoding = None;
    loop {
        let mut line = String::new();
        if buf_reader.read_line(&mut line).await.unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("range:") {
            range_header = Some(trimmed["range:".len()..].trim().to_string());
        }
        if let Some(value) = lower.strip_prefix("accept-encoding:") {
            accept_encoding = Some(value.trim().to_owned());
        }
    }
    assert_eq!(accept_encoding.as_deref(), Some("identity"));

    if unavailable {
        writer.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
        return;
    }

    // Parse optional `bytes=X-Y`.
    let total = data.len();
    let mut content_range = String::new();
    let (status, slice): (&str, &[u8]) = if let Some(ref r) = range_header {
        // Strip "bytes=" prefix.
        let r = r.trim_start_matches("bytes=");
        if let Some((start_s, end_s)) = r.split_once('-') {
            let start: usize = start_s.parse().unwrap_or(0);
            let end: usize = end_s.parse().unwrap_or(total.saturating_sub(1));
            let end = end.min(total.saturating_sub(1));
            content_range = format!("Content-Range: bytes {start}-{end}/{total}\r\n");
            ("206 Partial Content", &data[start..=end])
        } else {
            ("200 OK", &data[..])
        }
    } else {
        ("200 OK", &data[..])
    };

    let content_len = slice.len();
    let header = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: application/octet-stream\r\n\
         Content-Length: {content_len}\r\n\
         {etag_header}\
         {content_range}\
         {content_encoding}\
         Accept-Ranges: bytes\r\n\
         Connection: close\r\n\
         \r\n"
    );
    let _ = writer.write_all(header.as_bytes()).await;
    let _ = writer.write_all(slice).await;
}

#[tokio::test]
async fn open_and_get_tile_over_http() {
    assert!(
        std::path::Path::new(FIXTURE_PATH).exists(),
        "Run pmtiles_local first to generate {FIXTURE_PATH}"
    );
    let bytes = tokio::fs::read(FIXTURE_PATH).await.unwrap();
    let data = Arc::new(bytes);

    let unavailable = Arc::new(AtomicBool::new(false));
    let (port, _shutdown, _) = start_range_server(
        data,
        unavailable.clone(),
        Arc::new(Mutex::new("")),
        STRONG_ETAG,
    )
    .await;

    let cfg = PmtilesConfig {
        id: "h".into(),
        path: format!("http://127.0.0.1:{port}/sample.pmtiles"),
        serve_as: None,
        description: None,
    };

    let src = HttpPmtilesSource::open(cfg).await.expect("open");
    assert_eq!(src.id(), "h");
    assert_eq!(src.tile_info().format, TileFormat::Mvt);

    let resp = src
        .get_tile(TileCoord { z: 0, x: 0, y: 0 }, None)
        .await
        .unwrap();
    assert!(!resp.data.is_empty(), "tile data should be non-empty");
    unavailable.store(true, Ordering::Release);
    let error = src
        .get_tile(TileCoord { z: 0, x: 0, y: 0 }, None)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), maptile_core::error::ErrorKind::Unavailable);
}

#[tokio::test]
async fn versioned_url_still_requires_a_strong_etag() {
    use maptile_core::error::MaptileError;

    let data = Arc::new(tokio::fs::read(FIXTURE_PATH).await.unwrap());
    for header in ["", "ETag: W/\"fixture-v1\"\r\n", STRONG_ETAG] {
        let (port, _shutdown, _) = start_range_server(
            data.clone(),
            Arc::new(AtomicBool::new(false)),
            Arc::new(Mutex::new("")),
            header,
        )
        .await;
        let result = HttpPmtilesSource::open(PmtilesConfig {
            id: "versioned".into(),
            path: format!("http://127.0.0.1:{port}/v1/sample.pmtiles?version=1"),
            serve_as: None,
            description: None,
        })
        .await;
        if header == STRONG_ETAG {
            result.unwrap();
        } else {
            let error = result.unwrap_err();
            assert!(
                matches!(&error, MaptileError::Backend(cause)
                    if matches!(cause.downcast_ref(), Some(pmtiles::PmtError::Reading(e))
                        if e.kind() == std::io::ErrorKind::InvalidData && e.to_string().contains("strong ETag"))),
                "{error:?}"
            );
        }
    }
}

#[tokio::test]
async fn concurrent_readers_share_one_http_leaf_range() {
    let unavailable = Arc::new(AtomicBool::new(false));
    let (port, _shutdown, requests) = start_range_server(
        Arc::new(fixture::leaf_archive(0)),
        unavailable.clone(),
        Arc::new(Mutex::new("")),
        STRONG_ETAG,
    )
    .await;
    let cfg = PmtilesConfig {
        id: "first".into(),
        path: format!("http://127.0.0.1:{port}/map.pmtiles"),
        serve_as: None,
        description: None,
    };
    let cache = PmtDirectoryCache::default();
    let first = HttpPmtilesSource::open_with_cache(cfg.clone(), cache.clone())
        .await
        .unwrap();
    let second = HttpPmtilesSource::open_with_cache(
        PmtilesConfig {
            id: "second".into(),
            ..cfg
        },
        cache.clone(),
    )
    .await
    .unwrap();
    let coord = fixture::coord(4_999);
    unavailable.store(true, Ordering::Release);
    let failed = first.get_tile(coord, None).await.unwrap_err();
    assert_eq!(failed.kind(), maptile_core::error::ErrorKind::Unavailable);
    unavailable.store(false, Ordering::Release);
    let start = requests.load(Ordering::Relaxed);
    let (a, b) =
        tokio::try_join!(first.get_tile(coord, None), second.get_tile(coord, None)).unwrap();
    assert_eq!(a.data.as_ref(), 4_999u64.to_le_bytes());
    assert_eq!(a.data, b.data);
    assert_eq!(
        requests.load(Ordering::Relaxed) - start,
        3,
        "one leaf range and two tile ranges"
    );
    cache.run_pending_tasks().await;
    assert!(cache.weighted_size() > 0);
}

#[tokio::test]
async fn rejects_non_identity_codings_on_open_and_tile_read() {
    use maptile_core::error::MaptileError;

    let data = Arc::new(tokio::fs::read(FIXTURE_PATH).await.unwrap());
    let identity = "Content-Encoding: iDeNtItY,\tIDENTITY\r\nContent-Encoding: identity\r\n";
    let codings = Arc::new(Mutex::new(identity));
    let (port, _shutdown, _) = start_range_server(
        data,
        Arc::new(AtomicBool::new(false)),
        codings.clone(),
        STRONG_ETAG,
    )
    .await;
    let cfg = PmtilesConfig {
        id: "coded".into(),
        path: format!("http://127.0.0.1:{port}/sample.pmtiles"),
        serve_as: None,
        description: None,
    };
    let source = HttpPmtilesSource::open(cfg.clone()).await.unwrap();
    let xyz = TileCoord { z: 0, x: 0, y: 0 };
    let expected = source.get_tile(xyz, None).await.unwrap().data;
    let assert_encoded_range = |error: MaptileError| {
        assert!(
            matches!(
                &error,
                MaptileError::Backend(cause)
                    if matches!(cause.downcast_ref(), Some(pmtiles::PmtError::RangeRequestsUnsupported))
            ),
            "{error:?}"
        );
    };
    for encoded in [
        "Content-Encoding: gzip\r\n",
        "Content-Encoding: identity\r\nContent-Encoding: gzip\r\n",
        "Content-Encoding: identity, BR\r\n",
    ] {
        *codings.lock().unwrap() = encoded;
        assert_encoded_range(HttpPmtilesSource::open(cfg.clone()).await.unwrap_err());
        assert_encoded_range(source.get_tile(xyz, None).await.unwrap_err());
    }
    *codings.lock().unwrap() = identity;
    assert_eq!(source.get_tile(xyz, None).await.unwrap().data, expected);
}
