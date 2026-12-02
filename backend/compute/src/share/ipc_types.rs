//! Typed IPC request/response payloads for the EDMS Share subsystem.
//!
//! Each struct matches the JSON shape sent via `edms-child` stdin, and what
//! `edms-child` returns in `IpcCallback.result` (with `IpcCallback.success` and
//! `IpcCallback.error` conveying overall pass/fail).
//!
//! All fields use `snake_case` matching existing `edms-child` IPC tasks.

use crate::share::aggregator::EndpointEntry;
use crate::share::transfer::TransferStatus;
use serde::{Deserialize, Serialize};

fn default_true() -> bool {
    true
}

// ─── share_init_session ──────────────────────────────────────────────────────

/// Request: initialize a new share session workspace under `{edms_root}/temp/share/`.
///
/// `source_zip_path` and `source_dir_path` are both optional:
/// - Provide one to stage immediately (`status = Staged`, `bundle.zip` ready).
/// - Omit both to create an empty session (`status = Initialized`) ready for
///   [`ShareAggregateRequest`].
#[derive(Debug, Deserialize)]
pub struct ShareInitSessionRequest {
    /// Optional explicit session ID (UUID v4 generated if omitted).
    #[serde(default)]
    pub session_id: Option<String>,

    /// Human-readable collection name being shared.
    pub collection_name: String,

    /// Optional configurable chunk size in bytes (defaults to `32 KiB`).
    #[serde(default)]
    pub chunk_size: Option<usize>,

    /// Optional path to an existing ZIP archive to stage immediately.
    #[serde(default)]
    pub source_zip_path: Option<String>,

    /// Optional path to an uncompressed takeout directory to package and stage.
    #[serde(default)]
    pub source_dir_path: Option<String>,

    /// Filesystem root of this EDMS instance (defaults to `EDMS_ROOT` env or platform default).
    #[serde(default)]
    pub edms_root: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ShareInitSessionResponse {
    pub session_id: String,
    pub session_dir: String,
    pub collection_name: String,
    pub chunk_size: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bundle_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bundle_checksum: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bundle_size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_chunks: Option<u32>,
}

// ─── share_aggregate ─────────────────────────────────────────────────────────

/// Request: aggregate EQP data files for the specified endpoints into `{session_dir}/staged/`,
/// and (by default) package them into `bundle.zip`.
#[derive(Debug, Deserialize)]
pub struct ShareAggregateRequest {
    pub session_id: String,
    pub collection_name: String,
    /// Endpoint list (supports `{ "eid": "E0001-AAA", "endpoint_url": "..." }`).
    #[serde(default)]
    pub endpoints: Vec<EndpointEntry>,
    /// Convenience alias: plain list of EID strings if `endpoints` is empty.
    #[serde(default)]
    pub endpoint_ids: Vec<String>,
    /// Optional extra metadata embedded under `"share"` in `repoview-manifest.json`.
    #[serde(default)]
    pub extra_manifest_meta: Option<serde_json::Value>,
    /// Whether to immediately package `staged/` into normalized `bundle.zip` (default: `true`).
    #[serde(default = "default_true")]
    pub stage_bundle: bool,
    #[serde(default)]
    pub edms_root: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ShareAggregateResponse {
    pub session_id: String,
    pub eids_copied: usize,
    pub files_copied: usize,
    pub missing_eids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bundle_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bundle_checksum: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bundle_size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_chunks: Option<u32>,
}

// ─── share_read_chunk ────────────────────────────────────────────────────────

/// Request: read a single chunk (O(1) file seek) from the staged `bundle.zip`.
#[derive(Debug, Deserialize)]
pub struct ShareReadChunkRequest {
    pub session_id: String,
    /// Zero-based chunk index to read.
    pub chunk_index: u32,
    /// Optional override for chunk size in bytes; defaults to `manifest.chunk_size`.
    #[serde(default)]
    pub chunk_size: Option<usize>,
    #[serde(default)]
    pub edms_root: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ShareReadChunkResponse {
    pub session_id: String,
    pub chunk_index: u32,
    pub total_chunks: u32,
    pub offset: u64,
    /// Base64-encoded raw chunk bytes.
    pub data_b64: String,
    /// Lowercase hex SHA-256 of the raw decoded chunk bytes.
    pub checksum: String,
    pub is_last: bool,
}

// ─── share_receive_chunk ─────────────────────────────────────────────────────

/// Request: verify per-chunk SHA-256 and atomically persist a received chunk on
/// the destination EDMS. Supports out-of-order delivery.
#[derive(Debug, Deserialize)]
pub struct ShareReceiveChunkRequest {
    pub session_id: String,
    pub chunk_index: u32,
    pub total_chunks: u32,
    #[serde(default)]
    pub offset: u64,
    /// Base64-encoded chunk payload.
    pub data_b64: String,
    /// Expected hex SHA-256 for this chunk.
    pub checksum: String,
    #[serde(default)]
    pub is_last: bool,
    #[serde(default)]
    pub edms_root: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ShareReceiveChunkResponse {
    pub session_id: String,
    pub chunk_index: u32,
    pub received_count: u32,
    pub total_chunks: u32,
    pub is_complete: bool,
}

// ─── share_reassemble ────────────────────────────────────────────────────────

/// Request: reassemble all received chunks into `bundle.zip`, verify full-file
/// SHA-256, audit ZIP paths/manifest, and place into `storage/imports/compressed/collections/`.
#[derive(Debug, Deserialize)]
pub struct ShareReassembleRequest {
    pub session_id: String,
    /// Expected total number of chunks (`ChunkAssembler` rejects missing chunks).
    pub total_chunks: u32,
    /// Expected hex SHA-256 of the full `bundle.zip`.
    pub expected_checksum: String,
    /// Collection name used as `{collection_name}.zip` in the import directory.
    pub collection_name: String,
    /// Clean up `parts/` after successful placement (default: `true`).
    #[serde(default = "default_true")]
    pub cleanup_parts: bool,
    #[serde(default)]
    pub edms_root: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ShareReassembleResponse {
    pub session_id: String,
    pub placed_path: String,
    pub computed_checksum: String,
    pub file_size: u64,
    pub entry_count: usize,
    pub has_manifest: bool,
}

// ─── share_transfer_state ────────────────────────────────────────────────────

/// Request: initialize, read, or atomically update `{session_dir}/transfer_state.json`.
#[derive(Debug, Deserialize)]
pub struct ShareTransferStateRequest {
    pub session_id: String,
    /// Optional creation payload — if supplied and `transfer_state.json` does
    /// not yet exist, creates a fresh `TransferRecord`.
    #[serde(default)]
    pub init: Option<TransferInitPayload>,
    /// Optional atomic mutation applied after loading/creating the record.
    #[serde(default)]
    pub update: Option<TransferUpdatePayload>,
    #[serde(default)]
    pub edms_root: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct TransferInitPayload {
    pub collection_name: String,
    pub source_edms_id: String,
    pub destination_edms_id: String,
}

#[derive(Debug, Deserialize)]
pub struct TransferUpdatePayload {
    #[serde(default)]
    pub add_chunks_generated: u32,
    #[serde(default)]
    pub add_chunks_sent: u32,
    #[serde(default)]
    pub add_chunks_acknowledged: u32,
    #[serde(default)]
    pub add_chunks_verified: u32,
    #[serde(default)]
    pub archive_size: Option<u64>,
    #[serde(default)]
    pub archive_checksum: Option<String>,
    #[serde(default)]
    pub total_chunk_count: Option<u32>,
    #[serde(default)]
    pub advance_to_status: Option<String>,
    #[serde(default)]
    pub fail_reason: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ShareTransferStateResponse {
    pub transfer_id: String,
    pub session_id: String,
    pub collection_name: String,
    pub source_edms_id: String,
    pub destination_edms_id: String,
    pub status: TransferStatus,
    pub total_archive_size: Option<u64>,
    pub total_chunk_count: Option<u32>,
    pub chunks_generated: u32,
    pub chunks_sent: u32,
    pub chunks_acknowledged: u32,
    pub chunks_verified: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archive_checksum: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<String>,
}

// ─── share_resume_status ─────────────────────────────────────────────────────

/// Request: inspect which chunk indices already exist on disk in `{session_dir}/parts/`
/// so an interrupted transfer can resume by sending only `missing_indices`.
#[derive(Debug, Deserialize)]
pub struct ShareResumeStatusRequest {
    pub session_id: String,
    pub total_chunks: u32,
    #[serde(default)]
    pub edms_root: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ShareResumeStatusResponse {
    pub session_id: String,
    pub total_chunks: u32,
    pub received_count: u32,
    pub is_complete: bool,
    pub received_indices: Vec<u32>,
    pub missing_indices: Vec<u32>,
}

// ─── share_cleanup ───────────────────────────────────────────────────────────

/// Request: delete a single share session workspace (`session_id`) and/or sweep
/// expired `share_*` folders older than `max_age_secs`.
#[derive(Debug, Deserialize)]
pub struct ShareCleanupRequest {
    /// Specific session to delete immediately.
    #[serde(default)]
    pub session_id: Option<String>,
    /// Optional TTL threshold (seconds): removes all `share_*` workspaces whose
    /// last-activity time is at least `max_age_secs` old.
    #[serde(default)]
    pub max_age_secs: Option<u64>,
    #[serde(default)]
    pub edms_root: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ShareCleanupResponse {
    /// Whether the targeted `session_id` existed and was removed (`false` if not supplied or absent).
    pub session_removed: bool,
    /// Session IDs removed by the TTL expiration sweep (empty if `max_age_secs` was not set).
    pub expired_removed: Vec<String>,
}
