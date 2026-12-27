//! Tiered body storage helpers (Phase 10a.1–10a.2).
//!
//! Shared utilities for the tiered body storage pattern described in
//! `docs/ENTERPRISE_PERF_SECURITY.md` §6.3–6.4:
//!
//! - Bodies smaller than [`INLINE_THRESHOLD`] are stored inline in the
//!   main `requests`/`responses` tables.
//! - Bodies >= [`INLINE_THRESHOLD`] are stored in a separate
//!   `traffic_bodies` table, compressed with zstd (level 3).
//! - The `compressed` flag on each row indicates whether zstd was
//!   applied; old (uncompressed) rows are read as-is.
//!
//! For bodies > 1MB, an S3-backed storage backend can be implemented by
//! extending the `storage_type` column with `'s3'` and storing the S3
//! key instead of the body bytes. See ENTERPRISE_PERF_SECURITY.md §6.3.

use crate::Error;

/// Bodies smaller than this (in bytes) are stored inline in the main
/// traffic table. Larger bodies go to the `traffic_bodies` table.
pub const INLINE_THRESHOLD: usize = 4 * 1024;

/// zstd compression level for body storage (level 3 — fast).
pub const ZSTD_LEVEL: i32 = 3;

/// Don't compress bodies smaller than this — the overhead outweighs
/// the savings.
pub const COMPRESSION_THRESHOLD: usize = 256;

/// Storage type for a body row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyStorageType {
    /// Stored inline in the main traffic table.
    Inline,
    /// Stored in the `traffic_bodies` table (PostgreSQL TOAST or
    /// SQLite BLOB).
    Toast,
    /// Stored in S3 (not implemented; the `traffic_bodies` row holds
    /// the S3 key instead of body bytes).
    S3,
}

impl BodyStorageType {
    /// Serialize to the string stored in the `storage_type` column.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inline => "inline",
            Self::Toast => "toast",
            Self::S3 => "s3",
        }
    }

    /// Deserialize from the `storage_type` column string. Unknown
    /// values default to [`Self::Toast`] (the original behavior).
    pub fn parse_str(s: &str) -> Self {
        match s {
            "inline" => Self::Inline,
            "s3" => Self::S3,
            _ => Self::Toast,
        }
    }
}

/// Compress a body with zstd (level 3). Returns the compressed bytes
/// and `true` if compression actually reduced the size (otherwise the
/// original bytes are returned with `false`).
pub fn compress_body(body: &[u8]) -> (Vec<u8>, bool) {
    if body.len() <= COMPRESSION_THRESHOLD {
        return (body.to_vec(), false);
    }
    match zstd::stream::encode_all(body, ZSTD_LEVEL) {
        Ok(compressed) if compressed.len() < body.len() => (compressed, true),
        _ => (body.to_vec(), false),
    }
}

/// Maximum allowed size of a decompressed body (128 MiB) to guard against
/// zstd decompression bombs.
const MAX_DECOMPRESSED_BODY_BYTES: u64 = 128 * 1024 * 1024;

/// Decompress a body if the `compressed` flag is true; otherwise return
/// the bytes as-is.
pub fn decompress_body(body: &[u8], compressed: bool) -> Result<Vec<u8>, Error> {
    if !compressed {
        return Ok(body.to_vec());
    }
    use std::io::Read;
    let decoder = zstd::stream::Decoder::new(body)
        .map_err(|e| Error::Config(format!("zstd decompression init failed: {e}")))?;
    let mut out = Vec::new();
    decoder
        .take(MAX_DECOMPRESSED_BODY_BYTES + 1)
        .read_to_end(&mut out)
        .map_err(|e| Error::Config(format!("zstd decompression failed: {e}")))?;
    if out.len() as u64 > MAX_DECOMPRESSED_BODY_BYTES {
        return Err(Error::Config(
            "decompressed body exceeds maximum allowed size".into(),
        ));
    }
    Ok(out)
}

/// Classify a body by size to determine its storage tier.
///
/// Returns `Some(type)` if the body should be stored (non-empty), or
/// `None` if the body is empty / not captured.
pub fn classify_body(body: Option<&[u8]>) -> Option<BodyStorageType> {
    let body = body?;
    if body.is_empty() {
        return None;
    }
    if body.len() < INLINE_THRESHOLD {
        Some(BodyStorageType::Inline)
    } else {
        Some(BodyStorageType::Toast)
    }
}
