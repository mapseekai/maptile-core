//! Unified payload encoding helpers.
//!
//! Tile payloads moved through `maptile-core` carry a [`TileInfo`] that
//! describes both the wire [`TileFormat`] and the compression
//! [`TileEncoding`]. Sources are not consistent about whether they return
//! compressed or uncompressed bytes, so callers (transcoders, MVT layer
//! mergers, raster pipelines) need a single place to decode and re-encode.
//!
//! This module is intentionally `http`-free: it works on `Bytes` and exposes
//! a small `decode`/`encode_as` API.

use bytes::Bytes;
use std::io::Read;
use std::sync::{Arc, OnceLock};
use tokio::sync::Semaphore;

pub use crate::sources::{TileEncoding, TileFormat, TileInfo};

use crate::error::{MaptileError, MaptileResult};
use crate::sources::TileResponse;

/// Maximum decoded tile payload retained by the transport layer.
pub const MAX_DECODED_TILE_BYTES: usize = 16 * 1024 * 1024;

static BLOCKING_SLOTS: OnceLock<Arc<Semaphore>> = OnceLock::new();

tokio::task_local! {
    pub(crate) static SOURCE_READ_LEASE: Arc<crate::control::SourceReadLease>;
    pub(crate) static CATALOG_BUILD_LEASE: Arc<crate::control::CatalogBuildLease>;
}

/// Configure the process-wide budget for this crate's bounded blocking work.
/// Call once at application startup, before opening sources or running async
/// decoding, encoding or other bounded CPU work. Without configuration the
/// budget defaults to available parallelism, capped at 16.
///
/// Returns `Config` for zero, values above [`Semaphore::MAX_PERMITS`], or if
/// the budget was already configured or used. Live jobs are never moved to a
/// replacement semaphore. Separate processes have independent budgets.
///
/// ```
/// maptile_core::transport::configure_blocking_concurrency(8)?;
/// # Ok::<(), maptile_core::error::MaptileError>(())
/// ```
pub fn configure_blocking_concurrency(limit: usize) -> MaptileResult<()> {
    configure_semaphore(&BLOCKING_SLOTS, limit, "blocking concurrency")
}

pub(crate) fn configure_semaphore(
    slot: &OnceLock<Arc<Semaphore>>,
    limit: usize,
    name: &str,
) -> MaptileResult<()> {
    if !(1..=Semaphore::MAX_PERMITS).contains(&limit) {
        return Err(MaptileError::Config(format!(
            "{name} must be between 1 and {}",
            Semaphore::MAX_PERMITS
        )));
    }
    slot.set(Arc::new(Semaphore::new(limit))).map_err(|_| {
        MaptileError::Config(format!(
            "{name} is already initialized; configure it before first use"
        ))
    })
}

/// Decode a payload with the default output limit. Already decoded bytes
/// share their allocation; they are checked against the same limit.
pub fn decode(data: &Bytes, encoding: TileEncoding) -> MaptileResult<Bytes> {
    decode_with_limit(data, encoding, MAX_DECODED_TILE_BYTES)
}

/// Decode a payload, rejecting output larger than `max_bytes` before it
/// can grow beyond the bound. The limit also applies to uncompressed input.
pub fn decode_with_limit(
    data: &Bytes,
    encoding: TileEncoding,
    max_bytes: usize,
) -> MaptileResult<Bytes> {
    match encoding {
        TileEncoding::Uncompressed | TileEncoding::Internal => {
            check_decoded_size(data.len(), max_bytes)?;
            Ok(data.clone())
        }
        TileEncoding::Gzip => read_decoded(flate2::read::MultiGzDecoder::new(&data[..]), max_bytes),
        TileEncoding::Zlib => read_decoded(flate2::read::ZlibDecoder::new(&data[..]), max_bytes),
        TileEncoding::Brotli => read_decoded(brotli::Decompressor::new(&data[..], 4096), max_bytes),
        #[cfg(feature = "zstd")]
        TileEncoding::Zstd => {
            let mut reader = zstd::stream::read::Decoder::new(&data[..])
                .map_err(|e| MaptileError::Transcode(format!("zstd decode: {e}")))?;
            // Bound the decoder's internal window as well as the output buffer.
            reader
                .window_log_max(24)
                .map_err(|e| MaptileError::Transcode(format!("zstd window: {e}")))?;
            read_decoded(reader, max_bytes)
        }
        #[cfg(not(feature = "zstd"))]
        TileEncoding::Zstd => Err(zstd_unavailable()),
    }
}

pub(crate) fn check_decoded_size(size: usize, max_bytes: usize) -> MaptileResult<()> {
    if size > max_bytes {
        return Err(MaptileError::PayloadTooLarge { limit: max_bytes });
    }
    Ok(())
}

fn read_decoded(mut reader: impl Read, max_bytes: usize) -> MaptileResult<Bytes> {
    let mut out = Vec::new();
    reader
        .by_ref()
        .take(max_bytes as u64)
        .read_to_end(&mut out)
        .map_err(|e| MaptileError::Transcode(format!("tile decode: {e}")))?;
    let mut extra = [0_u8; 1];
    if reader
        .read(&mut extra)
        .map_err(|e| MaptileError::Transcode(format!("tile decode: {e}")))?
        != 0
    {
        return Err(MaptileError::PayloadTooLarge { limit: max_bytes });
    }
    Ok(Bytes::from(out))
}

/// Run CPU/blocking work with process-wide admission. The permit belongs
/// to the closure so cancelling its waiter does not release capacity early.
pub(crate) async fn run_blocking<T: Send + 'static>(
    work: impl FnOnce() -> MaptileResult<T> + Send + 'static,
) -> MaptileResult<T> {
    let slots = BLOCKING_SLOTS.get_or_init(|| {
        let parallelism = std::thread::available_parallelism().map_or(1, usize::from);
        Arc::new(Semaphore::new(parallelism.clamp(1, 16)))
    });
    let permit = Arc::clone(slots)
        .acquire_owned()
        .await
        .map_err(MaptileError::backend)?;
    spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
    .map_err(MaptileError::backend)?
}

/// Keep catalog ownership through the worker and the disposal of an abandoned result.
pub(crate) fn spawn_blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> impl Future<Output = Result<T, tokio::task::JoinError>> {
    let reading = SOURCE_READ_LEASE.try_with(Arc::clone).ok();
    let building = CATALOG_BUILD_LEASE.try_with(Arc::clone).ok();
    let span = tracing::Span::current();
    let dispatch = tracing::dispatcher::get_default(Clone::clone);
    let job = tokio::task::spawn_blocking(move || {
        // The captured span may be the last child of a cancelled request.
        let output = tracing::dispatcher::with_default(&dispatch, move || span.in_scope(work));
        (output, reading, building)
    });
    async move { job.await.map(|(result, _, _)| result) }
}

#[cfg(any(feature = "postgres", feature = "mbtiles"))]
pub(crate) async fn finish_discovery_open<T: Send + 'static>(
    open: impl Future<Output = MaptileResult<T>> + Send + 'static,
) -> MaptileResult<T> {
    let Ok(lease) = CATALOG_BUILD_LEASE.try_with(Arc::clone) else {
        return open.await;
    };
    // A cancelled waiter can leave a database worker running or discard its newly opened pool.
    let (result, _) = tokio::spawn(async move {
        let result = CATALOG_BUILD_LEASE.scope(lease.clone(), open).await;
        (result, lease)
    })
    .await
    .map_err(MaptileError::backend)?;
    result
}

/// Decode on a bounded blocking worker, keeping CPU work off Tokio workers.
pub async fn decode_async(data: Bytes, encoding: TileEncoding) -> MaptileResult<Bytes> {
    if matches!(
        encoding,
        TileEncoding::Uncompressed | TileEncoding::Internal
    ) {
        check_decoded_size(data.len(), MAX_DECODED_TILE_BYTES)?;
        return Ok(data);
    }
    run_blocking(move || decode(&data, encoding)).await
}

pub(crate) async fn validate_tile_payload(tile: &TileResponse) -> MaptileResult<()> {
    check_decoded_size(tile.data.len(), MAX_DECODED_TILE_BYTES)?;
    if tile.info.encoding.is_encoded() {
        decode_async(tile.data.clone(), tile.info.encoding).await?;
    }
    Ok(())
}

/// Encode on a bounded blocking worker. Uncompressed output shares its input.
pub async fn encode_as_async(data: Bytes, encoding: TileEncoding) -> MaptileResult<Bytes> {
    check_decoded_size(data.len(), MAX_DECODED_TILE_BYTES)?;
    if matches!(
        encoding,
        TileEncoding::Uncompressed | TileEncoding::Internal
    ) {
        return Ok(data);
    }
    run_blocking(move || encode_as(&data, encoding)).await
}

/// Re-encode an *uncompressed* payload to the requested wire encoding. Pass
/// `TileEncoding::Uncompressed` (or `Internal`) to skip compression.
pub fn encode_as(uncompressed: &[u8], encoding: TileEncoding) -> MaptileResult<Bytes> {
    check_decoded_size(uncompressed.len(), MAX_DECODED_TILE_BYTES)?;
    match encoding {
        TileEncoding::Uncompressed | TileEncoding::Internal => {
            Ok(Bytes::copy_from_slice(uncompressed))
        }
        TileEncoding::Gzip => gzip_encode(uncompressed).map(Bytes::from),
        TileEncoding::Zlib => zlib_encode(uncompressed).map(Bytes::from),
        TileEncoding::Brotli => brotli_encode(uncompressed).map(Bytes::from),
        #[cfg(feature = "zstd")]
        TileEncoding::Zstd => zstd_encode(uncompressed).map(Bytes::from),
        #[cfg(not(feature = "zstd"))]
        TileEncoding::Zstd => Err(zstd_unavailable()),
    }
}

/// Translate a payload from one encoding to another. Decodes then re-encodes
/// only when the encodings differ.
pub fn recode(data: &Bytes, from: TileEncoding, to: TileEncoding) -> MaptileResult<Bytes> {
    if from == to {
        return Ok(data.clone());
    }
    let raw = decode(data, from)?;
    encode_as(&raw, to)
}

fn gzip_encode(data: &[u8]) -> MaptileResult<Vec<u8>> {
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write;
    // Level 6 — flate2's default; the standard balance between
    // compression ratio and CPU. nginx and most CDNs ship at the same
    // level. Explicit here so the choice is documented at the call
    // site rather than relying on the upstream default.
    let mut enc = GzEncoder::new(Vec::with_capacity(data.len()), Compression::new(6));
    enc.write_all(data)
        .map_err(|e| MaptileError::Transcode(format!("gzip encode: {e}")))?;
    enc.finish()
        .map_err(|e| MaptileError::Transcode(format!("gzip finish: {e}")))
}

fn zlib_encode(data: &[u8]) -> MaptileResult<Vec<u8>> {
    use flate2::Compression;
    use flate2::write::ZlibEncoder;
    use std::io::Write;
    let mut enc = ZlibEncoder::new(Vec::with_capacity(data.len()), Compression::default());
    enc.write_all(data)
        .map_err(|e| MaptileError::Transcode(format!("zlib encode: {e}")))?;
    enc.finish()
        .map_err(|e| MaptileError::Transcode(format!("zlib finish: {e}")))
}

fn brotli_encode(data: &[u8]) -> MaptileResult<Vec<u8>> {
    let mut out = Vec::with_capacity(data.len());
    // Brotli's algorithm default is quality=11 (max). For per-request
    // tile compression that's ~10× too slow — a 3 MB MVT takes ~1 s
    // at q=11 vs ~150 ms at q=4 with only ~5–10 % size penalty. Web
    // servers (nginx, Cloudflare) typically use q=4–6 for dynamic
    // content; we match that.
    let params = brotli::enc::BrotliEncoderParams {
        quality: 4,
        ..Default::default()
    };
    let mut input = data;
    brotli::BrotliCompress(&mut input, &mut out, &params)
        .map_err(|e| MaptileError::Transcode(format!("brotli encode: {e:?}")))?;
    Ok(out)
}

#[cfg(feature = "zstd")]
fn zstd_encode(data: &[u8]) -> MaptileResult<Vec<u8>> {
    zstd::stream::encode_all(data, 0)
        .map_err(|e| MaptileError::Transcode(format!("zstd encode: {e}")))
}

#[cfg(not(feature = "zstd"))]
fn zstd_unavailable() -> MaptileError {
    MaptileError::Unsupported("zstd requires the zstd feature".into())
}

/// Inspect the first few bytes for a magic-number match. Useful when a source
/// reports `TileEncoding::Uncompressed` but the payload is actually compressed
/// (common for legacy MBTiles dumps).
#[must_use]
pub fn sniff_encoding(data: &[u8]) -> Option<TileEncoding> {
    TileEncoding::detect(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &[u8] = b"hello, maptile-core transport!";

    #[test]
    fn cancelled_blocking_waiter_closes_trace_parent() {
        let traces = crate::test_traces::Traces::default();
        tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap()
            .block_on(async {
                let (started, ready) = tokio::sync::oneshot::channel();
                let (resume, release) = std::sync::mpsc::channel();
                let blocker = tokio::task::spawn_blocking(move || {
                    started.send(()).unwrap();
                    release.recv().unwrap();
                });
                ready.await.unwrap();
                {
                    let _subscriber = traces.subscribe();
                    let parent = tracing::info_span!("blocking.request");
                    let worker = parent.in_scope(|| tracing::info_span!("blocking.work"));
                    drop(worker.in_scope(|| spawn_blocking(|| ())));
                }
                assert_eq!(traces.count(&["blocking.request"], &[]), 0);
                resume.send(()).unwrap();
                blocker.await.unwrap();
                // With one blocking worker, this runs after the abandoned job.
                tokio::task::spawn_blocking(|| ()).await.unwrap();
            });
        assert_eq!(traces.count(&["blocking.request", "blocking.work"], &[]), 1);
        assert_eq!(traces.count(&["blocking.request"], &[]), 1, "{traces:#?}");
    }

    #[test]
    fn configured_blocking_budget_is_shared_and_survives_waiter_cancellation() {
        const CHILD: &str = "MAPTILE_BLOCKING_BUDGET_TEST";
        let Ok(limit) = std::env::var(CHILD) else {
            for limit in ["default", "1", "32"] {
                let output = std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "transport::tests::configured_blocking_budget_is_shared_and_survives_waiter_cancellation",
                        "--nocapture",
                    ])
                    .env(CHILD, limit)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            return;
        };
        if limit == "default" {
            tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(run_blocking(|| Ok(())))
                .unwrap();
            let expected = std::thread::available_parallelism()
                .map_or(1, usize::from)
                .clamp(1, 16);
            assert_eq!(BLOCKING_SLOTS.get().unwrap().available_permits(), expected);
            assert!(configure_blocking_concurrency(4).is_err());
            return;
        }
        let limit: usize = limit.parse().unwrap();
        for invalid in [0, Semaphore::MAX_PERMITS + 1] {
            assert!(matches!(
                configure_blocking_concurrency(invalid),
                Err(MaptileError::Config(_))
            ));
        }
        configure_blocking_concurrency(limit).unwrap();
        assert!(configure_blocking_concurrency(limit + 1).is_err());
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let (started, entered) = tokio::sync::oneshot::channel();
            let (release, wait) = std::sync::mpsc::channel();
            let first = tokio::spawn(run_blocking(move || {
                let _ = started.send(());
                let _ = wait.recv();
                Ok(())
            }));
            entered.await.unwrap();
            first.abort();
            assert!(first.await.unwrap_err().is_cancelled());
            let slots = BLOCKING_SLOTS.get().unwrap();
            assert_eq!(slots.available_permits(), limit - 1);
            let remaining = slots
                .clone()
                .acquire_many_owned((limit - 1) as u32)
                .await
                .unwrap();
            let second = run_blocking(|| Ok(42));
            tokio::pin!(second);
            assert!(futures_util::poll!(&mut second).is_pending());
            release.send(()).unwrap();
            assert_eq!(
                tokio::time::timeout(std::time::Duration::from_secs(2), second)
                    .await
                    .unwrap()
                    .unwrap(),
                42
            );
            drop(remaining);
            assert_eq!(slots.available_permits(), limit);
        });
    }

    #[test]
    fn all_decoders_enforce_output_limit() {
        let raw = vec![42; 64 * 1024];
        for encoding in [
            TileEncoding::Uncompressed,
            TileEncoding::Gzip,
            TileEncoding::Zlib,
            TileEncoding::Brotli,
            #[cfg(feature = "zstd")]
            TileEncoding::Zstd,
        ] {
            let encoded = encode_as(&raw, encoding).unwrap();
            assert!(decode_with_limit(&encoded, encoding, raw.len() - 1).is_err());
            assert_eq!(
                decode_with_limit(&encoded, encoding, raw.len()).unwrap(),
                raw
            );
        }
    }

    #[tokio::test]
    async fn async_roundtrip_and_passthrough() {
        let raw = Bytes::from_static(SAMPLE);
        let pointer = raw.as_ptr();
        let passed = encode_as_async(raw.clone(), TileEncoding::Uncompressed)
            .await
            .unwrap();
        assert_eq!(passed.as_ptr(), pointer);
        let encoded = encode_as_async(raw.clone(), TileEncoding::Gzip)
            .await
            .unwrap();
        assert_eq!(
            decode_async(encoded, TileEncoding::Gzip).await.unwrap(),
            raw
        );
    }

    #[test]
    fn roundtrip_gzip() {
        let encoded = encode_as(SAMPLE, TileEncoding::Gzip).unwrap();
        assert_eq!(sniff_encoding(&encoded), Some(TileEncoding::Gzip));
        let decoded = decode(&encoded, TileEncoding::Gzip).unwrap();
        assert_eq!(&decoded[..], SAMPLE);
    }

    #[test]
    fn concatenated_gzip_members_share_one_output_limit() {
        let member = encode_as(b"abc", TileEncoding::Gzip).unwrap();
        let stream = Bytes::from([member.as_ref(), member.as_ref()].concat());
        assert_eq!(
            decode_with_limit(&stream, TileEncoding::Gzip, 6).unwrap(),
            &b"abcabc"[..]
        );
        assert!(matches!(
            decode_with_limit(&stream, TileEncoding::Gzip, 5),
            Err(MaptileError::PayloadTooLarge { .. })
        ));
    }

    #[test]
    fn roundtrip_zlib() {
        let encoded = encode_as(SAMPLE, TileEncoding::Zlib).unwrap();
        assert_eq!(sniff_encoding(&encoded), Some(TileEncoding::Zlib));
        let decoded = decode(&encoded, TileEncoding::Zlib).unwrap();
        assert_eq!(&decoded[..], SAMPLE);
    }

    #[test]
    fn sniff_encoding_accepts_non_32k_valid_zlib_headers() {
        // CMF=0x08 (256-byte window, deflate), FLG=0x1d -> (0x08*256 + 0x1d) = 2077 = 31 * 67
        assert_eq!(sniff_encoding(&[0x08, 0x1d]), Some(TileEncoding::Zlib));
        // CMF=0x68 (16K window, deflate), FLG=0x81 -> (0x68*256 + 0x81) = 26753 = 31 * 863
        assert_eq!(sniff_encoding(&[0x68, 0x81]), Some(TileEncoding::Zlib));
        assert_eq!(sniff_encoding(&[0x78, 0x00]), None);
    }

    #[test]
    fn roundtrip_brotli() {
        let encoded = encode_as(SAMPLE, TileEncoding::Brotli).unwrap();
        let decoded = decode(&encoded, TileEncoding::Brotli).unwrap();
        assert_eq!(&decoded[..], SAMPLE);
    }

    #[cfg(feature = "zstd")]
    #[test]
    fn roundtrip_zstd() {
        let encoded = encode_as(SAMPLE, TileEncoding::Zstd).unwrap();
        assert_eq!(sniff_encoding(&encoded), Some(TileEncoding::Zstd));
        let decoded = decode(&encoded, TileEncoding::Zstd).unwrap();
        assert_eq!(&decoded[..], SAMPLE);
    }

    #[cfg(not(feature = "zstd"))]
    #[test]
    fn zstd_is_detected_and_rejected_without_codec() {
        let frame = Bytes::from_static(&[0x28, 0xb5, 0x2f, 0xfd]);
        assert_eq!(sniff_encoding(&frame), Some(TileEncoding::Zstd));
        assert!(decode(&frame, TileEncoding::Zstd).is_err());
        assert!(encode_as(SAMPLE, TileEncoding::Zstd).is_err());
    }

    #[test]
    fn passthrough_uncompressed() {
        let raw = Bytes::from_static(SAMPLE);
        assert_eq!(decode(&raw, TileEncoding::Uncompressed).unwrap(), raw);
        assert_eq!(decode(&raw, TileEncoding::Internal).unwrap(), raw);
    }

    #[test]
    fn recode_short_circuit_on_match() {
        let encoded = encode_as(SAMPLE, TileEncoding::Gzip).unwrap();
        let again = recode(&encoded, TileEncoding::Gzip, TileEncoding::Gzip).unwrap();
        assert_eq!(encoded, again);
    }

    #[cfg(feature = "zstd")]
    #[test]
    fn recode_gzip_to_zstd() {
        let gz = encode_as(SAMPLE, TileEncoding::Gzip).unwrap();
        let zst = recode(&gz, TileEncoding::Gzip, TileEncoding::Zstd).unwrap();
        let raw = decode(&zst, TileEncoding::Zstd).unwrap();
        assert_eq!(&raw[..], SAMPLE);
    }
}
