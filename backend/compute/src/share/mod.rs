//! EDMS Share subsystem inside `compute`.
//!
//! Provides isolated, disk-backed building blocks for peer-to-peer collection
//! sharing routed through `edms-child`:
//! - [`session`]: Safe temporary session workspace creation, path validation,
//!   ZIP/directory staging into `bundle.zip`, atomic manifest persistence,
//!   O(1)-seekable buffered bundle reader, and cleanup.
//! - [`transfer`]: Per-transfer identity (`TransferId`), 10-state lifecycle
//!   (`TransferStatus`), progress counters (`TransferRecord`), and disk-backed
//!   `TransferStore` for cross-process state persistence.
//! - [`aggregator`]: Pure-filesystem EQP staging (`globalEQPData/{EID}/`)
//!   producing `repoview-manifest.json` and `Tables-meta.md`.
//! - [`chunker`]: Source chunking (`ChunkReader`) and out-of-order atomic
//!   destination reassembly (`ChunkAssembler`) with per-chunk and full-file SHA-256.
//! - [`archive`]: Portable POSIX-normalized ZIP creation, pre-import security
//!   & manifest auditing (`audit_bundle_zip`), and import folder placement.
//! - [`ipc_types`]: Serde request/response contracts for `edms-child` tasks.

pub mod aggregator;
pub mod archive;
pub mod chunker;
pub mod ipc_types;
pub mod session;
pub mod transfer;

pub use session::{
    BundleSlice, DEFAULT_CANDIDATE_CHUNK_SIZE, DEFAULT_STAGED_BUNDLE_NAME, InitializedSession,
    SessionInitConfig, SessionStatus, ShareError, ShareManifest, ShareSessionManager, ShareSource,
    StagedBundleReader, compute_file_sha256_streaming, stream_copy_and_hash,
    validate_collection_name, validate_session_id,
};

pub use transfer::{TransferId, TransferRecord, TransferStatus, TransferStore, TRANSFER_STATE_FILE};

pub use aggregator::{
    AggregateConfig, AggregateResult, EndpointEntry,
    STAGED_DATA_DIR, MANIFEST_FILE, META_FILE, EQP_DATA_DIR,
    aggregate_collection,
};

pub use chunker::{
    AssemblyResult, Chunk, ChunkAssembler, ChunkReader, ChunkStreamAssembler,
    CHUNK_FILE_EXT, CHUNK_FILE_PREFIX, INCOMING_BUNDLE_FILE, RECEIVED_BITMAP_FILE,
    chunk_part_filename,
};

pub use archive::{
    audit_bundle_zip, create_normalized_zip, create_normalized_zip_with_mode,
    place_into_import, ZipAuditReport, ZipCompressionMode,
};

pub use ipc_types::{
    ShareAggregateRequest, ShareAggregateResponse,
    ShareCleanupRequest, ShareCleanupResponse,
    ShareInitSessionRequest, ShareInitSessionResponse,
    ShareReadChunkRequest, ShareReadChunkResponse,
    ShareReassembleRequest, ShareReassembleResponse,
    ShareReceiveChunkRequest, ShareReceiveChunkResponse,
    ShareResumeStatusRequest, ShareResumeStatusResponse,
    ShareTransferStateRequest, ShareTransferStateResponse,
    TransferInitPayload, TransferUpdatePayload,
};
