use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use rusqlite::types::{ToSqlOutput, Value, ValueRef};
use std::io::{Read, Write};

use crate::error::{StorageError, StorageResult};

/// Minimum uncompressed byte length eligible for `DTA1` zlib compression.
pub const DTA1_MIN_BYTES: usize = 512;
/// Maximum uncompressed byte length accepted by `DTA1` encode/decode (16 MiB decompression-bomb cap).
pub const DTA1_MAX_BYTES: usize = 16 * 1024 * 1024;
/// Fixed 12-byte `DTA1` header: 4-byte magic + 4-byte LE orig_len + 4-byte LE comp_len.
pub const DTA1_HEADER_BYTES: usize = 12;
const DTA1_MAGIC: &[u8; 4] = b"DTA1";

/// Encoded representation stored in `resolved_address_schedule_payloads.payload_json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EncodedAuditPayload {
    Text(String),
    Blob(Vec<u8>),
}

impl EncodedAuditPayload {
    pub fn to_sql_value(&self) -> Value {
        match self {
            Self::Text(s) => Value::Text(s.clone()),
            Self::Blob(b) => Value::Blob(b.clone()),
        }
    }

    pub fn as_sql_output(&self) -> ToSqlOutput<'_> {
        match self {
            Self::Text(s) => ToSqlOutput::Borrowed(ValueRef::Text(s.as_bytes())),
            Self::Blob(b) => ToSqlOutput::Borrowed(ValueRef::Blob(b.as_slice())),
        }
    }
}

/// Binary framing compatible with C# `DTEK.Shared.Scheduling.ResolvedAuditPayload`.
pub struct ResolvedAuditPayload;

impl ResolvedAuditPayload {
    /// Compresses UTF-8 JSON into a `DTA1` zlib blob if `512 <= len <= 16 MiB` and
    /// `(12 + compressed_len) + 32 < utf8_len`; otherwise returns the original `TEXT`.
    pub fn compress(json: &str) -> StorageResult<EncodedAuditPayload> {
        let utf8 = json.as_bytes();
        if utf8.len() < DTA1_MIN_BYTES || utf8.len() > DTA1_MAX_BYTES {
            return Ok(EncodedAuditPayload::Text(json.to_owned()));
        }

        let mut frame = Vec::with_capacity(utf8.len());
        frame.extend_from_slice(DTA1_MAGIC);
        frame.extend_from_slice(&[0u8; 8]);
        {
            let mut encoder = ZlibEncoder::new(&mut frame, Compression::fast());
            encoder.write_all(utf8)?;
            encoder.finish()?;
        }

        if frame.len().saturating_add(32) >= utf8.len() {
            return Ok(EncodedAuditPayload::Text(json.to_owned()));
        }

        let orig_len = i32::try_from(utf8.len()).map_err(|_| {
            StorageError::InvalidData("Resolved audit payload length exceeds i32.".to_owned())
        })?;
        let comp_len =
            i32::try_from(frame.len().saturating_sub(DTA1_HEADER_BYTES)).map_err(|_| {
                StorageError::InvalidData("Compressed audit payload length exceeds i32.".to_owned())
            })?;

        if let Some(slot) = frame.get_mut(4..8) {
            slot.copy_from_slice(&orig_len.to_le_bytes());
        }
        if let Some(slot) = frame.get_mut(8..12) {
            slot.copy_from_slice(&comp_len.to_le_bytes());
        }

        Ok(EncodedAuditPayload::Blob(frame))
    }

    /// Decodes a SQLite `TEXT` or `DTA1` `BLOB` value with strict bounds and decompression-bomb protection.
    pub fn decode_value_ref(value: ValueRef<'_>) -> StorageResult<String> {
        match value {
            ValueRef::Text(bytes) => String::from_utf8(bytes.to_vec()).map_err(|_| {
                StorageError::InvalidData("Resolved audit payload is not valid UTF-8.".to_owned())
            }),
            ValueRef::Blob(frame) => Self::decode_frame(frame),
            _ => Err(StorageError::InvalidData(
                "Unsupported resolved audit payload format.".to_owned(),
            )),
        }
    }

    /// Decodes a raw `DTA1` binary frame into a validated UTF-8 JSON string.
    pub fn decode_frame(frame: &[u8]) -> StorageResult<String> {
        let header = frame.get(0..DTA1_HEADER_BYTES).ok_or_else(|| {
            StorageError::InvalidData("Unsupported resolved audit payload format.".to_owned())
        })?;
        let magic = header.get(0..4).ok_or_else(|| {
            StorageError::InvalidData("Unsupported resolved audit payload format.".to_owned())
        })?;
        if magic != DTA1_MAGIC {
            return Err(StorageError::InvalidData(
                "Unsupported resolved audit payload format.".to_owned(),
            ));
        }

        let orig_bytes: [u8; 4] = header
            .get(4..8)
            .and_then(|s| s.try_into().ok())
            .ok_or_else(|| {
                StorageError::InvalidData("Invalid resolved audit payload header.".to_owned())
            })?;
        let comp_bytes: [u8; 4] = header
            .get(8..12)
            .and_then(|s| s.try_into().ok())
            .ok_or_else(|| {
                StorageError::InvalidData("Invalid resolved audit payload header.".to_owned())
            })?;

        let orig_len_i32 = i32::from_le_bytes(orig_bytes);
        let comp_len_i32 = i32::from_le_bytes(comp_bytes);

        let orig_len = usize::try_from(orig_len_i32).map_err(|_| {
            StorageError::InvalidData("Invalid resolved audit payload length.".to_owned())
        })?;
        let comp_len = usize::try_from(comp_len_i32).map_err(|_| {
            StorageError::InvalidData("Invalid resolved audit payload length.".to_owned())
        })?;

        if !(DTA1_MIN_BYTES..=DTA1_MAX_BYTES).contains(&orig_len)
            || comp_len != frame.len().saturating_sub(DTA1_HEADER_BYTES)
            || frame.len() >= orig_len
        {
            return Err(StorageError::InvalidData(
                "Invalid resolved audit payload length.".to_owned(),
            ));
        }

        let compressed = frame.get(DTA1_HEADER_BYTES..).ok_or_else(|| {
            StorageError::InvalidData("Invalid resolved audit payload length.".to_owned())
        })?;

        // Bounded decompression: read at most `orig_len + 1` bytes into a modestly sized initial
        // buffer so a spoofed 16 MiB header with tiny/invalid zlib cannot trigger eager allocation.
        let mut decoder = ZlibDecoder::new(compressed).take((orig_len as u64).saturating_add(1));
        let mut output = Vec::with_capacity(orig_len.min(64 * 1024));
        decoder.read_to_end(&mut output)?;

        if output.len() > orig_len {
            return Err(StorageError::InvalidData(
                "Resolved audit payload exceeds its declared size.".to_owned(),
            ));
        }
        if output.len() < orig_len {
            return Err(StorageError::InvalidData(
                "Resolved audit payload truncated before declared size.".to_owned(),
            ));
        }

        String::from_utf8(output).map_err(|_| {
            StorageError::InvalidData("Resolved audit payload is not valid UTF-8.".to_owned())
        })
    }
}
