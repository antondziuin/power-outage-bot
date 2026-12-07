use std::io::{Read, Write};

use flate2::{read::ZlibDecoder, write::ZlibEncoder, Compression};

use crate::error::CoreError;

/// Maximum uncompressed payload size accepted or produced by `DTA1` framing (16 MiB).
pub const MAX_AUDIT_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;

/// Minimum payload size eligible for `DTA1` compression.
pub const MIN_AUDIT_PAYLOAD_COMPRESS_BYTES: usize = 512;

/// Fixed 12-byte header: `"DTA1"` + `i32` LE original length + `i32` LE compressed length.
pub const AUDIT_PAYLOAD_HEADER_BYTES: usize = 12;

const DTA1_MAGIC: &[u8; 4] = b"DTA1";

/// Encoded form stored in `resolved_address_schedule_payloads.payload_json` (either SQLite TEXT or BLOB).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EncodedAuditPayload {
    Text(String),
    Dta1(Vec<u8>),
}

/// Binary `DTA1` zlib framing codec matching `Shared/ResolvedAuditPayload.cs` byte-for-byte.
pub struct ResolvedAuditPayload;

impl ResolvedAuditPayload {
    /// Compresses `json` into a `DTA1` frame when `512 <= utf8.len() <= 16 MiB` and
    /// compression saves more than 32 bytes; otherwise returns raw `EncodedAuditPayload::Text`.
    pub fn compress(json: &str) -> Result<EncodedAuditPayload, CoreError> {
        let utf8 = json.as_bytes();
        if !(MIN_AUDIT_PAYLOAD_COMPRESS_BYTES..=MAX_AUDIT_PAYLOAD_BYTES).contains(&utf8.len()) {
            return Ok(EncodedAuditPayload::Text(json.to_string()));
        }

        let mut output = Vec::with_capacity(AUDIT_PAYLOAD_HEADER_BYTES + utf8.len() / 2);
        output.extend_from_slice(DTA1_MAGIC);
        output.extend_from_slice(&[0u8; 8]);

        let mut encoder = ZlibEncoder::new(output, Compression::fast());
        encoder
            .write_all(utf8)
            .map_err(|e| CoreError::AuditPayloadIo(e.to_string()))?;
        let mut frame = encoder
            .finish()
            .map_err(|e| CoreError::AuditPayloadIo(e.to_string()))?;

        if frame.len().saturating_add(32) >= utf8.len() {
            return Ok(EncodedAuditPayload::Text(json.to_string()));
        }

        let orig_len =
            i32::try_from(utf8.len()).map_err(|_| CoreError::InvalidAuditPayloadLength)?;
        let comp_len = i32::try_from(frame.len() - AUDIT_PAYLOAD_HEADER_BYTES)
            .map_err(|_| CoreError::InvalidAuditPayloadLength)?;

        frame[4..8].copy_from_slice(&orig_len.to_le_bytes());
        frame[8..12].copy_from_slice(&comp_len.to_le_bytes());

        Ok(EncodedAuditPayload::Dta1(frame))
    }

    /// Decodes a `DTA1` binary blob back to its exact UTF-8 JSON string, enforcing strict
    /// length, decompression-bomb (16 MiB), and trailing-data checks.
    pub fn decode_bytes(frame: &[u8]) -> Result<String, CoreError> {
        if frame.len() < AUDIT_PAYLOAD_HEADER_BYTES || &frame[0..4] != DTA1_MAGIC {
            return Err(CoreError::UnsupportedAuditPayloadFormat);
        }

        let length = i32::from_le_bytes([frame[4], frame[5], frame[6], frame[7]]);
        let compressed_length = i32::from_le_bytes([frame[8], frame[9], frame[10], frame[11]]);

        let Ok(length_usize) = usize::try_from(length) else {
            return Err(CoreError::InvalidAuditPayloadLength);
        };
        let Ok(compressed_usize) = usize::try_from(compressed_length) else {
            return Err(CoreError::InvalidAuditPayloadLength);
        };

        if !(MIN_AUDIT_PAYLOAD_COMPRESS_BYTES..=MAX_AUDIT_PAYLOAD_BYTES).contains(&length_usize)
            || compressed_usize != frame.len() - AUDIT_PAYLOAD_HEADER_BYTES
            || frame.len() >= length_usize
        {
            return Err(CoreError::InvalidAuditPayloadLength);
        }

        let decoder = ZlibDecoder::new(&frame[AUDIT_PAYLOAD_HEADER_BYTES..]);
        let initial_cap = frame
            .len()
            .saturating_mul(2)
            .min(length_usize)
            .min(64 * 1024);
        let mut bytes = Vec::with_capacity(initial_cap);
        let max_read = (length_usize as u64).saturating_add(1);
        decoder
            .take(max_read)
            .read_to_end(&mut bytes)
            .map_err(|e| CoreError::AuditPayloadIo(e.to_string()))?;

        if bytes.len() > length_usize {
            return Err(CoreError::AuditPayloadTrailingData);
        }
        if bytes.len() < length_usize {
            return Err(CoreError::AuditPayloadIo(
                "truncated zlib payload: fewer bytes than declared".to_string(),
            ));
        }

        String::from_utf8(bytes).map_err(|_| CoreError::InvalidAuditPayloadUtf8)
    }

    /// Decodes either raw SQLite `TEXT` or a `DTA1` `BLOB`.
    pub fn decode(encoded: &EncodedAuditPayload) -> Result<String, CoreError> {
        match encoded {
            EncodedAuditPayload::Text(text) => Ok(text.clone()),
            EncodedAuditPayload::Dta1(bytes) => Self::decode_bytes(bytes),
        }
    }
}
