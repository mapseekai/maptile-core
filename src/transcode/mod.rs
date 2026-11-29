//! Tile-format conversion and encoded-payload entry points.
//!
//! With the `mlt` feature, [`transcode`] converts MVT to MLT and MLT to MVT.
//! Same-format requests return the supplied tile content. This entry point
//! accepts uncompressed bytes. Input and converted output are limited to
//! [`crate::transport::MAX_DECODED_TILE_BYTES`].
//!
//! [`transcode_with_gzip`] recognizes gzip, zstd, and zlib payloads and decodes
//! them before conversion. When the transport encoding is known, use
//! [`crate::transport::decode`] with that encoding, then call [`transcode`].
//!
//! Most of the heavy lifting in `mvt_mlt` (with the `mlt` feature enabled) is adapted from
//! `tileserver-rs/crates/tileserver-rs/src/transcode.rs` under the MIT license;
//! see `third_party/tileserver-rs/LICENSE`. The MVT protobuf schema is shared
//! with [`crate::sources::mvt`].

#[cfg(feature = "mlt")]
pub mod mvt_mlt;

use crate::error::{MaptileError, MaptileResult};
use crate::sources::{TileEncoding, TileFormat};
use crate::transport::{MAX_DECODED_TILE_BYTES, check_decoded_size};
use bytes::Bytes;

/// Transcode uncompressed tile bytes from one format to another.
///
/// # Errors
///
/// Returns [`MaptileError::PayloadTooLarge`] if the input or output exceeds
/// [`MAX_DECODED_TILE_BYTES`], [`MaptileError::Resource`] if a conversion exceeds
/// its memory or work budget, and [`MaptileError::Transcode`] for unsupported
/// format pairs. Invalid tile data also returns an error when conversion is required.
pub fn transcode(data: &[u8], from: TileFormat, to: TileFormat) -> MaptileResult<Bytes> {
    check_decoded_size(data.len(), MAX_DECODED_TILE_BYTES)?;
    if from == to {
        return Ok(Bytes::copy_from_slice(data));
    }

    match (from, to) {
        #[cfg(feature = "mlt")]
        (TileFormat::Mvt, TileFormat::Mlt) => mvt_mlt::mvt_to_mlt(data),
        #[cfg(feature = "mlt")]
        (TileFormat::Mlt, TileFormat::Mvt) => mvt_mlt::mlt_to_mvt(data),
        (from, to) => Err(MaptileError::Transcode(format!(
            "unsupported transcode: {from:?} -> {to:?}"
        ))),
    }
}

/// Transcode uncompressed tile bytes on a bounded blocking worker in Tokio.
/// Requests for the existing format return the input bytes directly after
/// the same size check as [`transcode`].
/// Decode compressed input first with [`crate::transport::decode_async`].
///
/// # Errors
///
/// Returns the same conversion errors as [`transcode`] and a backend error
/// if the blocking worker fails to complete.
///
/// # Panics
///
/// Starting a blocking conversion outside a Tokio runtime panics.
pub async fn transcode_async(
    data: Bytes,
    from: TileFormat,
    to: TileFormat,
) -> MaptileResult<Bytes> {
    check_decoded_size(data.len(), MAX_DECODED_TILE_BYTES)?;
    if from == to {
        return Ok(data);
    }
    crate::transport::run_blocking(move || transcode(&data, from, to)).await
}

/// Detect gzip, zstd, or zlib input and decode it before calling [`transcode`].
/// Uncompressed input passes directly to the format converter. For Brotli,
/// decode explicitly with [`crate::transport::decode`] and
/// [`crate::sources::TileEncoding::Brotli`] before calling [`transcode`].
///
/// # Errors
///
/// Transport decoding and conversion errors retain their original variants,
/// including [`MaptileError::PayloadTooLarge`] and [`MaptileError::Resource`].
pub fn transcode_with_gzip(data: &[u8], from: TileFormat, to: TileFormat) -> MaptileResult<Bytes> {
    let encoding = crate::transport::sniff_encoding(data).unwrap_or(TileEncoding::Uncompressed);
    if encoding == TileEncoding::Uncompressed {
        return transcode(data, from, to);
    }
    let decoded = crate::transport::decode(&Bytes::copy_from_slice(data), encoding)?;
    transcode(&decoded, from, to)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_format_is_passthrough() {
        let body = b"\x01\x02\x03";
        let out = transcode(body, TileFormat::Mvt, TileFormat::Mvt).unwrap();
        assert_eq!(&out[..], body);
    }

    #[tokio::test]
    async fn same_format_async_reuses_bytes_at_limit() {
        let input = Bytes::from(vec![0; MAX_DECODED_TILE_BYTES]);
        let pointer = input.as_ptr();
        let output = transcode_async(input.clone(), TileFormat::Mvt, TileFormat::Mvt)
            .await
            .unwrap();
        assert_eq!(output.as_ptr(), pointer);
        assert_eq!(output.len(), MAX_DECODED_TILE_BYTES);
        assert_eq!(
            transcode(&input, TileFormat::Mvt, TileFormat::Mvt).unwrap(),
            input
        );
    }

    #[tokio::test]
    async fn transcode_rejects_oversized_input_before_dispatch() {
        let input = Bytes::from(vec![0; MAX_DECODED_TILE_BYTES + 1]);
        for (from, to) in [
            (TileFormat::Mvt, TileFormat::Mvt),
            (TileFormat::Mvt, TileFormat::Mlt),
            (TileFormat::Mlt, TileFormat::Mvt),
        ] {
            assert!(matches!(
                transcode(&input, from, to),
                Err(MaptileError::PayloadTooLarge { limit })
                    if limit == MAX_DECODED_TILE_BYTES
            ));
            let future = transcode_async(input.clone(), from, to);
            tokio::pin!(future);
            assert!(matches!(
                futures_util::poll!(&mut future),
                std::task::Poll::Ready(Err(MaptileError::PayloadTooLarge { limit }))
                    if limit == MAX_DECODED_TILE_BYTES
            ));
        }
        assert!(matches!(
            transcode_with_gzip(&input, TileFormat::Mvt, TileFormat::Mvt),
            Err(MaptileError::PayloadTooLarge { limit })
                if limit == MAX_DECODED_TILE_BYTES
        ));
    }

    #[test]
    fn compressed_transcode_preserves_payload_limit_error() {
        use std::io::Write;

        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder
            .write_all(&vec![0; MAX_DECODED_TILE_BYTES + 1])
            .unwrap();
        let compressed = encoder.finish().unwrap();

        assert!(matches!(
            transcode_with_gzip(&compressed, TileFormat::Mvt, TileFormat::Mvt),
            Err(MaptileError::PayloadTooLarge { limit })
                if limit == MAX_DECODED_TILE_BYTES
        ));
    }

    #[test]
    fn unsupported_pair_returns_error() {
        let res = transcode(&[], TileFormat::Png, TileFormat::Webp);
        assert!(matches!(res, Err(MaptileError::Transcode(_))));
    }

    #[test]
    fn transcode_with_gzip_passthrough_for_uncompressed_same_format() {
        let body = b"\x01\x02\x03";
        let out = transcode_with_gzip(body, TileFormat::Mvt, TileFormat::Mvt).unwrap();
        assert_eq!(&out[..], body);
    }

    #[test]
    fn transcode_with_gzip_decodes_gzipped_input_for_same_format() {
        // Round-trip: encode, then transcode_with_gzip should decode and
        // return the original bytes for a same-format request.
        let original = b"hello world payload";
        let gz = crate::transport::encode_as(original, crate::sources::TileEncoding::Gzip).unwrap();
        let out = transcode_with_gzip(&gz, TileFormat::Mvt, TileFormat::Mvt).unwrap();
        assert_eq!(&out[..], original);
    }
}
