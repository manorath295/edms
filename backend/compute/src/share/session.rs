//! Share session initialization, temporary staging, and cleanup.
//!
//! Every share transfer gets an isolated workspace under the configured
//! temporary root (`{edms_root}/temp/share/share_{session_id}/`) containing:
//! - `manifest.json` (written atomically via `tempfile::NamedTempFile`)
//! - `parts/` directory reserved for receiver chunk staging / reassembly
//! - `bundle.zip` normalized from either an existing ZIP archive or an
//!   uncompressed collection takeout directory (`zipops::zip_folder`)
//!
//! Because `edms-child` spawns a fresh child process per IPC request,
//! session state lives on disk in `manifest.json` rather than only in memory.

use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;
use thiserror::Error;
use uuid::Uuid;

/// Default payload chunk size (32 KiB) for Share staging and WebRTC DataChannel framing.
///
/// Kept comfortably below WebRTC SCTP's 64 KiB `maxMessageSize` limit even when
/// binary framing headers or JSON metadata are attached, while internal disk
/// `BufWriter` streams operate in 64 KiB blocks. Configurable via [`SessionInitConfig`].
pub const DEFAULT_CANDIDATE_CHUNK_SIZE: usize = 32 * 1024;

pub const SESSION_DIR_PREFIX: &str = "share_";
pub const MANIFEST_FILE_NAME: &str = "manifest.json";
pub const STAGED_PARTS_DIR_NAME: &str = "parts";
pub const DEFAULT_STAGED_BUNDLE_NAME: &str = "bundle.zip";

const MAX_IDENTIFIER_LEN: usize = 128;
/// Internal I/O buffer size used strictly for streaming disk copies and hashing
/// (decoupled from DataChannel chunk size).
const STREAM_IO_BUFFER_BYTES: usize = 64 * 1024;

/// Errors returned by share session staging and validation operations.
#[derive(Error, Debug)]
pub enum ShareError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    #[error("ZIP packaging error: {0}")]
    ZipPackage(String),

    #[error("Atomic file persist failed: {0}")]
    Persist(String),

    #[error("Invalid session ID: {0}")]
    InvalidSessionId(String),

    #[error("Invalid collection name: {0}")]
    InvalidCollectionName(String),

    #[error("Invalid chunk size {0}: must be greater than zero")]
    InvalidChunkSize(usize),

    #[error("Unsafe path blocked: {0}")]
    UnsafePath(String),

    #[error("Share session already exists: {0}")]
    SessionAlreadyExists(String),

    #[error("Share session not found: {0}")]
    SessionNotFound(String),

    #[error("Share session has no staged bundle: {0}")]
    NotStaged(String),

    #[error("Source input error: {0}")]
    SourceInput(String),

    #[error("Numeric overflow: {0}")]
    Overflow(String),

    #[error("Invalid state transition from {from} to {to}")]
    InvalidTransition { from: String, to: String },

    #[error("Checksum mismatch for {context}: expected {expected}, got {actual}")]
    ChecksumMismatch {
        expected: String,
        actual: String,
        context: String,
    },

    #[error("Chunk index {index} is out of range (total chunks: {total})")]
    InvalidChunkIndex { index: u32, total: u32 },

    #[error("Assembly incomplete: received {received} of {expected} chunks")]
    IncompleteAssembly { received: u32, expected: u32 },
}

/// Lifecycle state persisted inside `manifest.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    /// Session directory and manifest created; payload not yet staged.
    Initialized,
    /// Input normalized to `bundle.zip`, checksummed, and chunk count computed.
    Staged,
    /// Chunks are actively being sliced or queued.
    Chunking,
    /// Transfer is active between peers.
    Transferring,
    /// Receiver is assembling chunk files.
    Assembling,
    /// Receiver is validating full-file checksum.
    Verifying,
    /// Receiver is importing verified bundle into EDMS storage.
    Importing,
    /// Transfer and import finished cleanly.
    Completed,
    /// Session encountered an unrecoverable error.
    Failed,
}

/// Input format accepted by share session staging.
/// Keeps session initialization flexible across both collection export forms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShareSource {
    /// Input A: An already-packaged ZIP file (e.g. legacy export or pre-zipped bundle).
    ZipFile(PathBuf),
    /// Input B: An uncompressed directory (e.g. `storage/takeout/{name}/`).
    Directory(PathBuf),
}

impl ShareSource {
    /// Auto-detects whether `path` is a regular file (`ZipFile`) or a directory (`Directory`).
    pub fn detect<P: AsRef<Path>>(path: P) -> Result<Self, ShareError> {
        let p = path.as_ref();
        if p.is_file() {
            Ok(Self::ZipFile(p.to_path_buf()))
        } else if p.is_dir() {
            Ok(Self::Directory(p.to_path_buf()))
        } else {
            Err(ShareError::SourceInput(format!(
                "source path does not exist or is neither a file nor directory: {}",
                p.display()
            )))
        }
    }
}

/// Serializable metadata describing a share session (`manifest.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareManifest {
    pub session_id: String,
    pub collection_name: String,
    pub created_at: String,
    pub updated_at: String,
    pub status: SessionStatus,
    pub total_file_size: Option<u64>,
    pub chunk_size: usize,
    pub total_chunks: Option<u32>,
    pub file_checksum: Option<String>,
    pub staged_file_name: Option<String>,
}

impl ShareManifest {
    /// Calculates dynamic chunk count for `total_bytes` at `chunk_size`.
    /// Returns `0` for empty inputs and handles remainder chunks safely.
    pub fn calculate_total_chunks(total_bytes: u64, chunk_size: usize) -> Result<u32, ShareError> {
        if chunk_size == 0 {
            return Err(ShareError::InvalidChunkSize(chunk_size));
        }
        if total_bytes == 0 {
            return Ok(0);
        }
        let chunks = total_bytes.div_ceil(chunk_size as u64);
        u32::try_from(chunks).map_err(|_| {
            ShareError::Overflow(format!(
                "file size {total_bytes} at chunk size {chunk_size} exceeds u32 chunk index capacity"
            ))
        })
    }

    /// Recomputes expected chunk count when `total_file_size` is known.
    pub fn expected_chunks(&self) -> Result<Option<u32>, ShareError> {
        match self.total_file_size {
            Some(size) => Ok(Some(Self::calculate_total_chunks(size, self.chunk_size)?)),
            None => Ok(None),
        }
    }

    /// Computes expected byte size of 0-based `chunk_index`, handling the smaller final chunk.
    pub fn expected_chunk_len(&self, chunk_index: u32) -> Result<Option<usize>, ShareError> {
        let (Some(total_bytes), Some(total_chunks)) = (self.total_file_size, self.total_chunks)
        else {
            return Ok(None);
        };
        if self.chunk_size == 0 {
            return Err(ShareError::InvalidChunkSize(self.chunk_size));
        }
        if chunk_index >= total_chunks {
            return Ok(None);
        }
        let offset = (chunk_index as u64)
            .checked_mul(self.chunk_size as u64)
            .ok_or_else(|| ShareError::Overflow("chunk offset overflow".into()))?;
        let remaining = total_bytes.saturating_sub(offset);
        let len = remaining.min(self.chunk_size as u64) as usize;
        Ok(Some(len))
    }
}

/// Parameters required to initialize a new share session.
#[derive(Debug, Clone)]
pub struct SessionInitConfig {
    /// Optional explicit session ID. When `None`, a fresh UUIDv4 is generated.
    pub session_id: Option<String>,
    /// Collection name or identifier being shared.
    pub collection_name: String,
    /// Configurable payload chunk size in bytes. Defaults to [`DEFAULT_CANDIDATE_CHUNK_SIZE`].
    pub chunk_size: Option<usize>,
    /// Optional export input (ZIP file or uncompressed takeout directory) to normalize into `bundle.zip`.
    pub source: Option<ShareSource>,
}

impl SessionInitConfig {
    pub fn new(collection_name: impl Into<String>) -> Self {
        Self {
            session_id: None,
            collection_name: collection_name.into(),
            chunk_size: None,
            source: None,
        }
    }

    pub fn with_zip_file(collection_name: impl Into<String>, zip_path: impl AsRef<Path>) -> Self {
        let mut cfg = Self::new(collection_name);
        cfg.source = Some(ShareSource::ZipFile(zip_path.as_ref().to_path_buf()));
        cfg
    }

    pub fn with_directory(collection_name: impl Into<String>, dir_path: impl AsRef<Path>) -> Self {
        let mut cfg = Self::new(collection_name);
        cfg.source = Some(ShareSource::Directory(dir_path.as_ref().to_path_buf()));
        cfg
    }
}

/// Resolved filesystem paths and manifest produced by session initialization.
#[derive(Debug, Clone)]
pub struct InitializedSession {
    pub manifest: ShareManifest,
    pub session_dir: PathBuf,
    pub manifest_path: PathBuf,
    pub parts_dir: PathBuf,
    pub staged_bundle_path: Option<PathBuf>,
}

/// Raw sequential slice read from the staged `bundle.zip` for future `chunker.rs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleSlice {
    pub chunk_index: u32,
    pub total_chunks: u32,
    pub offset: u64,
    pub data: Vec<u8>,
    pub is_last: bool,
}

/// Incremental, memory-bounded reader over a session's staged `bundle.zip`.
///
/// Decouples staged file reading from any WebRTC framing format while honoring
/// the configurable `chunk_size` in [`ShareManifest`].
pub struct StagedBundleReader {
    manifest: ShareManifest,
    bundle_path: PathBuf,
    reader: BufReader<File>,
    next_index: u32,
    bytes_read: u64,
}

impl StagedBundleReader {
    pub fn manifest(&self) -> &ShareManifest {
        &self.manifest
    }

    pub fn bundle_path(&self) -> &Path {
        &self.bundle_path
    }

    pub fn bytes_read(&self) -> u64 {
        self.bytes_read
    }

    /// Opens a reader directly from a file path and a manifest.
    ///
    /// Used by `chunker` tests and IPC handlers that already know the bundle
    /// path without going through `ShareSessionManager`.
    pub fn open_from_path(
        bundle_path: impl AsRef<Path>,
        manifest: ShareManifest,
    ) -> Result<Self, ShareError> {
        let bundle_path = bundle_path.as_ref().to_path_buf();
        if !bundle_path.is_file() {
            return Err(ShareError::NotStaged(format!(
                "bundle not found: {}",
                bundle_path.display()
            )));
        }
        let file = File::open(&bundle_path)?;
        let buf_cap = manifest.chunk_size.min(STREAM_IO_BUFFER_BYTES).max(4096);
        let reader = BufReader::with_capacity(buf_cap, file);
        Ok(StagedBundleReader {
            manifest,
            bundle_path,
            reader,
            next_index: 0,
            bytes_read: 0,
        })
    }

    /// Reads the next chunk-sized slice (up to `manifest.chunk_size` bytes) without
    /// loading the rest of `bundle.zip` into RAM. Returns `Ok(None)` at EOF.
    pub fn read_next_slice(&mut self) -> Result<Option<BundleSlice>, ShareError> {
        let total_chunks = self.manifest.total_chunks.unwrap_or(0);
        if self.manifest.total_file_size == Some(0) || self.next_index >= total_chunks {
            return Ok(None);
        }

        let mut buf = vec![0u8; self.manifest.chunk_size];
        let filled = read_up_to(&mut self.reader, &mut buf)?;
        if filled == 0 {
            return Ok(None);
        }
        buf.truncate(filled);

        let chunk_index = self.next_index;
        let offset = self.bytes_read;
        self.bytes_read = self
            .bytes_read
            .checked_add(filled as u64)
            .ok_or_else(|| ShareError::Overflow("bundle read offset overflow".into()))?;
        self.next_index = self
            .next_index
            .checked_add(1)
            .ok_or_else(|| ShareError::Overflow("chunk index overflow".into()))?;

        let is_last = self.next_index == total_chunks
            || self
                .manifest
                .total_file_size
                .map(|total| self.bytes_read >= total)
                .unwrap_or(false);

        Ok(Some(BundleSlice {
            chunk_index,
            total_chunks,
            offset,
            data: buf,
            is_last,
        }))
    }

    /// Seeks directly to `chunk_index` in O(1) and reads that single slice.
    ///
    /// Used by stateless IPC handlers (`share_read_chunk`) so requesting chunk
    /// `k` does not re-read chunks `0..k` on every process invocation.
    pub fn read_slice_at(&mut self, chunk_index: u32) -> Result<Option<BundleSlice>, ShareError> {
        let total_chunks = self.manifest.total_chunks.unwrap_or(0);
        if self.manifest.total_file_size == Some(0) || chunk_index >= total_chunks {
            return Ok(None);
        }

        let offset = (chunk_index as u64)
            .checked_mul(self.manifest.chunk_size as u64)
            .ok_or_else(|| ShareError::Overflow("chunk seek offset overflow".into()))?;

        self.reader.seek(SeekFrom::Start(offset))?;
        self.next_index = chunk_index;
        self.bytes_read = offset;
        self.read_next_slice()
    }
}

/// Validates a session identifier against traversal, empty strings, and unsafe characters.
pub fn validate_session_id(session_id: &str) -> Result<(), ShareError> {
    if session_id.is_empty() || session_id.len() > MAX_IDENTIFIER_LEN {
        return Err(ShareError::InvalidSessionId(format!(
            "length must be 1..={MAX_IDENTIFIER_LEN}, got {}",
            session_id.len()
        )));
    }
    if session_id == "." || session_id == ".." {
        return Err(ShareError::InvalidSessionId(
            "relative path segment not allowed".into(),
        ));
    }
    if !session_id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(ShareError::InvalidSessionId(format!(
            "contains disallowed characters: '{session_id}'"
        )));
    }
    Ok(())
}

/// Validates a collection identifier before persisting it in a manifest.
pub fn validate_collection_name(collection_name: &str) -> Result<(), ShareError> {
    let trimmed = collection_name.trim();
    if trimmed.is_empty() || trimmed != collection_name {
        return Err(ShareError::InvalidCollectionName(
            "collection name must be non-empty without leading/trailing whitespace".into(),
        ));
    }
    if trimmed.len() > MAX_IDENTIFIER_LEN {
        return Err(ShareError::InvalidCollectionName(format!(
            "exceeds maximum length {MAX_IDENTIFIER_LEN}"
        )));
    }
    if trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
        || trimmed.contains('\0')
    {
        return Err(ShareError::InvalidCollectionName(format!(
            "unsafe characters in collection name: '{collection_name}'"
        )));
    }
    Ok(())
}

/// Computes total size and lowercase hex SHA-256 of `path` using fixed-size buffered I/O.
pub fn compute_file_sha256_streaming(path: &Path) -> Result<(u64, String), ShareError> {
    let file = File::open(path)?;
    let mut reader = BufReader::with_capacity(STREAM_IO_BUFFER_BYTES, file);
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; STREAM_IO_BUFFER_BYTES];
    let mut total_bytes: u64 = 0;

    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        total_bytes = total_bytes
            .checked_add(read as u64)
            .ok_or_else(|| ShareError::Overflow("file byte counter overflow".into()))?;
    }

    Ok((total_bytes, hex::encode(hasher.finalize())))
}

/// Streams `src` to `dst` via buffered I/O while computing byte size and SHA-256 in a single pass.
pub fn stream_copy_and_hash(src: &Path, dst: &Path) -> Result<(u64, String), ShareError> {
    let src_file = File::open(src)?;
    let dst_file = File::create(dst)?;

    let mut reader = BufReader::with_capacity(STREAM_IO_BUFFER_BYTES, src_file);
    let mut writer = BufWriter::with_capacity(STREAM_IO_BUFFER_BYTES, dst_file);
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; STREAM_IO_BUFFER_BYTES];
    let mut total_bytes: u64 = 0;

    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        let slice = &buffer[..read];
        writer.write_all(slice)?;
        hasher.update(slice);
        total_bytes = total_bytes
            .checked_add(read as u64)
            .ok_or_else(|| ShareError::Overflow("copied byte counter overflow".into()))?;
    }

    writer.flush()?;
    writer
        .into_inner()
        .map_err(|e| ShareError::Io(e.into_error()))?
        .sync_all()?;
    Ok((total_bytes, hex::encode(hasher.finalize())))
}

/// Manages share session staging directories under an EDMS temporary root.
#[derive(Debug, Clone)]
pub struct ShareSessionManager {
    temp_root: PathBuf,
}

impl ShareSessionManager {
    /// Creates a manager storing sessions directly under `temp_root`.
    pub fn new<P: AsRef<Path>>(temp_root: P) -> Self {
        Self {
            temp_root: temp_root.as_ref().to_path_buf(),
        }
    }

    /// Creates a manager using `{edms_root}/temp/share` per `FolderLayout` conventions.
    pub fn from_edms_root<P: AsRef<Path>>(edms_root: P) -> Self {
        Self::new(edms_root.as_ref().join("temp").join("share"))
    }

    pub fn temp_root(&self) -> &Path {
        &self.temp_root
    }

    fn ensure_canonical_root(&self) -> Result<PathBuf, ShareError> {
        fs::create_dir_all(&self.temp_root)?;
        Ok(self.temp_root.canonicalize()?)
    }

    /// Validates `session_id` and resolves `{temp_root}/share_{session_id}` safely.
    pub fn resolve_session_dir(&self, session_id: &str) -> Result<PathBuf, ShareError> {
        validate_session_id(session_id)?;
        let canonical_root = self.ensure_canonical_root()?;
        let expected_name = format!("{SESSION_DIR_PREFIX}{session_id}");
        let candidate = canonical_root.join(&expected_name);

        if candidate.exists() {
            let canonical_candidate = candidate.canonicalize()?;
            if !canonical_candidate.starts_with(&canonical_root)
                || canonical_candidate == canonical_root
            {
                return Err(ShareError::UnsafePath(format!(
                    "resolved session directory escapes temporary root: {}",
                    canonical_candidate.display()
                )));
            }
            return Ok(canonical_candidate);
        }

        if candidate.parent() != Some(canonical_root.as_path()) {
            return Err(ShareError::UnsafePath(format!(
                "invalid session directory hierarchy: {}",
                candidate.display()
            )));
        }

        Ok(candidate)
    }

    /// Initializes a share session directory, optionally staging a ZIP or folder into `bundle.zip`.
    pub fn init_session(&self, config: SessionInitConfig) -> Result<InitializedSession, ShareError> {
        validate_collection_name(&config.collection_name)?;

        let chunk_size = config.chunk_size.unwrap_or(DEFAULT_CANDIDATE_CHUNK_SIZE);
        if chunk_size == 0 {
            return Err(ShareError::InvalidChunkSize(chunk_size));
        }

        let session_id = match config.session_id {
            Some(id) => {
                validate_session_id(&id)?;
                id
            }
            None => Uuid::new_v4().to_string(),
        };

        let canonical_root = self.ensure_canonical_root()?;
        let session_dir = self.resolve_session_dir(&session_id)?;

        if session_dir.exists() {
            return Err(ShareError::SessionAlreadyExists(session_id));
        }

        fs::create_dir(&session_dir)?;
        let parts_dir = session_dir.join(STAGED_PARTS_DIR_NAME);
        if let Err(e) = fs::create_dir_all(&parts_dir) {
            let _ = fs::remove_dir_all(&session_dir);
            return Err(ShareError::Io(e));
        }

        let canonical_session = match session_dir.canonicalize() {
            Ok(p) if p.starts_with(&canonical_root) && p != canonical_root => p,
            Ok(p) => {
                let _ = fs::remove_dir_all(&session_dir);
                return Err(ShareError::UnsafePath(p.display().to_string()));
            }
            Err(e) => {
                let _ = fs::remove_dir_all(&session_dir);
                return Err(ShareError::Io(e));
            }
        };

        let now = Utc::now().to_rfc3339();
        let mut manifest = ShareManifest {
            session_id: session_id.clone(),
            collection_name: config.collection_name,
            created_at: now.clone(),
            updated_at: now,
            status: SessionStatus::Initialized,
            total_file_size: None,
            chunk_size,
            total_chunks: None,
            file_checksum: None,
            staged_file_name: None,
        };

        let mut staged_bundle_path = None;
        if let Some(source) = config.source {
            let bundle_path = canonical_session.join(DEFAULT_STAGED_BUNDLE_NAME);
            match normalize_source_into_bundle(&source, &bundle_path, chunk_size) {
                Ok((size, checksum, total_chunks)) => {
                    manifest.total_file_size = Some(size);
                    manifest.file_checksum = Some(checksum);
                    manifest.total_chunks = Some(total_chunks);
                    manifest.staged_file_name = Some(DEFAULT_STAGED_BUNDLE_NAME.to_string());
                    manifest.status = SessionStatus::Staged;
                    staged_bundle_path = Some(bundle_path);
                }
                Err(e) => {
                    let _ = fs::remove_dir_all(&canonical_session);
                    return Err(e);
                }
            }
        }

        let manifest_path = canonical_session.join(MANIFEST_FILE_NAME);
        if let Err(e) = write_manifest_atomic(&canonical_session, &manifest_path, &manifest) {
            let _ = fs::remove_dir_all(&canonical_session);
            return Err(e);
        }

        Ok(InitializedSession {
            manifest,
            session_dir: canonical_session,
            manifest_path,
            parts_dir,
            staged_bundle_path,
        })
    }

    /// Normalizes a prepared export source (ZIP file or takeout directory) into `bundle.zip`
    /// inside an already initialized session and atomically updates `manifest.json`.
    pub fn stage_source(
        &self,
        session_id: &str,
        source: ShareSource,
    ) -> Result<ShareManifest, ShareError> {
        let session_dir = self.resolve_session_dir(session_id)?;
        if !session_dir.exists() {
            return Err(ShareError::SessionNotFound(session_id.to_string()));
        }

        let mut manifest = self.load_manifest(session_id)?;
        let bundle_path = session_dir.join(DEFAULT_STAGED_BUNDLE_NAME);

        // Write via temp file in session dir first when staging into an existing session
        // so an interrupted re-stage never leaves a corrupt `bundle.zip`.
        let tmp_bundle = session_dir.join(format!(".staging-{}.zip", Uuid::new_v4()));
        let stage_result = normalize_source_into_bundle(&source, &tmp_bundle, manifest.chunk_size);
        let (size, checksum, total_chunks) = match stage_result {
            Ok(meta) => meta,
            Err(e) => {
                let _ = fs::remove_file(&tmp_bundle);
                return Err(e);
            }
        };

        if let Err(e) = fs::rename(&tmp_bundle, &bundle_path) {
            let _ = fs::remove_file(&tmp_bundle);
            return Err(ShareError::Io(e));
        }

        manifest.total_file_size = Some(size);
        manifest.file_checksum = Some(checksum);
        manifest.total_chunks = Some(total_chunks);
        manifest.staged_file_name = Some(DEFAULT_STAGED_BUNDLE_NAME.to_string());
        manifest.status = SessionStatus::Staged;
        manifest.updated_at = Utc::now().to_rfc3339();

        self.save_manifest_atomic(session_id, &manifest)?;
        Ok(manifest)
    }

    /// Loads `manifest.json` for an existing session.
    pub fn load_manifest(&self, session_id: &str) -> Result<ShareManifest, ShareError> {
        let session_dir = self.resolve_session_dir(session_id)?;
        let manifest_path = session_dir.join(MANIFEST_FILE_NAME);
        if !manifest_path.exists() {
            return Err(ShareError::SessionNotFound(session_id.to_string()));
        }
        let file = File::open(manifest_path)?;
        let reader = BufReader::new(file);
        Ok(serde_json::from_reader(reader)?)
    }

    /// Atomically updates `manifest.json` for an existing session.
    pub fn save_manifest_atomic(
        &self,
        session_id: &str,
        manifest: &ShareManifest,
    ) -> Result<(), ShareError> {
        if manifest.session_id != session_id {
            return Err(ShareError::InvalidSessionId(format!(
                "manifest session_id '{}' does not match '{session_id}'",
                manifest.session_id
            )));
        }
        let session_dir = self.resolve_session_dir(session_id)?;
        if !session_dir.exists() {
            return Err(ShareError::SessionNotFound(session_id.to_string()));
        }
        let manifest_path = session_dir.join(MANIFEST_FILE_NAME);
        write_manifest_atomic(&session_dir, &manifest_path, manifest)
    }

    /// Opens an incremental, buffered reader over the staged `bundle.zip` for future chunking.
    pub fn open_staged_bundle(&self, session_id: &str) -> Result<StagedBundleReader, ShareError> {
        let session_dir = self.resolve_session_dir(session_id)?;
        let manifest = self.load_manifest(session_id)?;
        let staged_name = manifest
            .staged_file_name
            .as_deref()
            .ok_or_else(|| ShareError::NotStaged(session_id.to_string()))?;

        // Enforce single relative filename to prevent tampered manifests escaping session_dir.
        if staged_name.contains(['/', '\\', ':', '\0']) || staged_name == ".." {
            return Err(ShareError::UnsafePath(format!(
                "manifest staged_file_name is unsafe: '{staged_name}'"
            )));
        }

        let bundle_path = session_dir.join(staged_name);
        if !bundle_path.is_file() {
            return Err(ShareError::NotStaged(format!(
                "staged bundle missing on disk: {}",
                bundle_path.display()
            )));
        }

        let file = File::open(&bundle_path)?;
        let buf_cap = manifest.chunk_size.min(STREAM_IO_BUFFER_BYTES).max(4096);
        let reader = BufReader::with_capacity(buf_cap, file);

        Ok(StagedBundleReader {
            manifest,
            bundle_path,
            reader,
            next_index: 0,
            bytes_read: 0,
        })
    }

    /// Safely deletes only the isolated `share_{session_id}` folder inside `temp_root`.
    /// Returns `Ok(true)` if removed, `Ok(false)` if it was already absent.
    pub fn cleanup_session(&self, session_id: &str) -> Result<bool, ShareError> {
        validate_session_id(session_id)?;
        if !self.temp_root.exists() {
            return Ok(false);
        }
        let canonical_root = self.temp_root.canonicalize()?;
        let expected_name = format!("{SESSION_DIR_PREFIX}{session_id}");
        let candidate = canonical_root.join(&expected_name);

        if !candidate.exists() {
            return Ok(false);
        }

        let canonical_target = candidate.canonicalize()?;
        let valid_prefix = canonical_target
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n == expected_name && n.starts_with(SESSION_DIR_PREFIX))
            .unwrap_or(false);

        if !valid_prefix
            || !canonical_target.starts_with(&canonical_root)
            || canonical_target == canonical_root
        {
            return Err(ShareError::UnsafePath(format!(
                "refusing to delete path outside session scope: {}",
                canonical_target.display()
            )));
        }

        fs::remove_dir_all(&canonical_target)?;
        Ok(true)
    }

    /// Removes expired `share_*` session folders inside `temp_root` whose
    /// last-activity age exceeds `max_age_secs` (inclusive of `0` = sweep all).
    ///
    /// Activity time is read from `manifest.json` (`updated_at` / `created_at`),
    /// falling back to directory modification time if no valid manifest exists.
    /// Returns the list of removed session IDs.
    pub fn cleanup_expired_sessions(&self, max_age_secs: u64) -> Result<Vec<String>, ShareError> {
        if !self.temp_root.exists() {
            return Ok(Vec::new());
        }
        let now = Utc::now();
        let cutoff = now - chrono::Duration::seconds(max_age_secs.min(i64::MAX as u64) as i64);
        let mut removed = Vec::new();

        for entry in fs::read_dir(&self.temp_root)? {
            let entry = entry?;
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let Some(session_id) = name.strip_prefix(SESSION_DIR_PREFIX) else {
                continue;
            };
            if validate_session_id(session_id).is_err() {
                continue;
            }

            let is_expired = if max_age_secs == 0 {
                true
            } else {
                session_last_updated(&path)
                    .map(|ts| ts <= cutoff)
                    .unwrap_or(false)
            };

            if is_expired && self.cleanup_session(session_id)? {
                removed.push(session_id.to_string());
            }
        }
        removed.sort();
        Ok(removed)
    }
}

fn session_last_updated(session_dir: &Path) -> Option<chrono::DateTime<Utc>> {
    let manifest_path = session_dir.join(MANIFEST_FILE_NAME);
    if let Ok(raw) = fs::read_to_string(&manifest_path) {
        if let Ok(manifest) = serde_json::from_str::<ShareManifest>(&raw) {
            if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(&manifest.updated_at) {
                return Some(dt.with_timezone(&Utc));
            }
            if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(&manifest.created_at) {
                return Some(dt.with_timezone(&Utc));
            }
        }
    }
    let modified = fs::metadata(session_dir).ok()?.modified().ok()?;
    Some(chrono::DateTime::<Utc>::from(modified))
}

/// Normalizes either `ShareSource::ZipFile` or `ShareSource::Directory` into `bundle_path`,
/// returning `(total_bytes, sha256_hex, total_chunks)` without loading full payloads into memory.
fn normalize_source_into_bundle(
    source: &ShareSource,
    bundle_path: &Path,
    chunk_size: usize,
) -> Result<(u64, String, u32), ShareError> {
    let (size, checksum) = match source {
        ShareSource::ZipFile(zip_src) => {
            if !zip_src.is_file() {
                return Err(ShareError::SourceInput(format!(
                    "expected existing ZIP file, not found or not a file: {}",
                    zip_src.display()
                )));
            }
            stream_copy_and_hash(zip_src, bundle_path)?
        }
        ShareSource::Directory(dir_src) => {
            if !dir_src.is_dir() {
                return Err(ShareError::SourceInput(format!(
                    "expected existing export directory, not found or not a directory: {}",
                    dir_src.display()
                )));
            }
            // Use normalized streaming ZIP packaging with POSIX '/' separators.
            crate::share::archive::create_normalized_zip(dir_src, bundle_path)?
        }
    };

    let total_chunks = ShareManifest::calculate_total_chunks(size, chunk_size)?;
    Ok((size, checksum, total_chunks))
}

fn read_up_to(reader: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        match reader.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(ref e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

fn write_manifest_atomic(
    dir: &Path,
    target_path: &Path,
    manifest: &ShareManifest,
) -> Result<(), ShareError> {
    let mut tmp = NamedTempFile::new_in(dir)?;
    {
        let mut writer = BufWriter::new(tmp.as_file_mut());
        serde_json::to_writer_pretty(&mut writer, manifest)?;
        writer.write_all(b"\n")?;
        writer.flush()?;
    }
    tmp.as_file().sync_all()?;
    tmp.persist(target_path)
        .map_err(|e| ShareError::Persist(e.to_string()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zipops;
    use tempfile::tempdir;
    use zip::ZipArchive;

    #[test]
    fn test_session_creation_and_manifest_roundtrip() {
        let dir = tempdir().unwrap();
        let manager = ShareSessionManager::from_edms_root(dir.path());

        let init = manager
            .init_session(SessionInitConfig::new("payments_v1"))
            .expect("session init should succeed");

        assert!(init.session_dir.exists());
        assert!(init.parts_dir.exists());
        assert!(init.manifest_path.exists());
        assert_eq!(init.manifest.collection_name, "payments_v1");
        assert_eq!(init.manifest.status, SessionStatus::Initialized);
        assert_eq!(init.manifest.chunk_size, DEFAULT_CANDIDATE_CHUNK_SIZE);
        assert_eq!(init.manifest.total_file_size, None);
        assert_eq!(init.manifest.total_chunks, None);
        assert_eq!(init.manifest.file_checksum, None);
        assert_eq!(init.manifest.staged_file_name, None);

        let loaded = manager.load_manifest(&init.manifest.session_id).unwrap();
        assert_eq!(loaded, init.manifest);
    }

    #[test]
    fn test_unique_session_directories_on_repeated_init() {
        let dir = tempdir().unwrap();
        let manager = ShareSessionManager::new(dir.path().join("share_tmp"));

        let s1 = manager.init_session(SessionInitConfig::new("col_a")).unwrap();
        let s2 = manager.init_session(SessionInitConfig::new("col_a")).unwrap();

        assert_ne!(s1.manifest.session_id, s2.manifest.session_id);
        assert_ne!(s1.session_dir, s2.session_dir);
        assert!(s1.session_dir.exists());
        assert!(s2.session_dir.exists());
    }

    #[test]
    fn test_zip_input_staging_and_checksum() {
        let dir = tempdir().unwrap();
        let manager = ShareSessionManager::new(dir.path().join("tmp"));

        // Build a valid real zip file as Input A
        let raw_dir = dir.path().join("raw");
        fs::create_dir_all(&raw_dir).unwrap();
        fs::write(raw_dir.join("repoview-manifest.json"), br#"{"kind":"collection"}"#).unwrap();

        let src_zip = dir.path().join("legacy_export.zip");
        zipops::zip_folder(&raw_dir, &src_zip).unwrap();
        let zip_bytes = fs::read(&src_zip).unwrap();
        let expected_sha = hex::encode(Sha256::digest(&zip_bytes));

        let mut cfg = SessionInitConfig::with_zip_file("orders_api", &src_zip);
        cfg.chunk_size = Some(128);

        let init = manager.init_session(cfg).unwrap();
        let bundle = init.staged_bundle_path.as_ref().unwrap();
        assert_eq!(bundle.file_name().unwrap().to_str().unwrap(), "bundle.zip");
        assert_eq!(fs::read(bundle).unwrap(), zip_bytes);
        assert_eq!(init.manifest.status, SessionStatus::Staged);
        assert_eq!(init.manifest.total_file_size, Some(zip_bytes.len() as u64));
        assert_eq!(init.manifest.file_checksum.as_deref(), Some(expected_sha.as_str()));
        assert_eq!(
            init.manifest.total_chunks,
            Some(ShareManifest::calculate_total_chunks(zip_bytes.len() as u64, 128).unwrap())
        );
    }

    #[test]
    fn test_directory_takeout_input_staging_preserves_structure() {
        let dir = tempdir().unwrap();
        let manager = ShareSessionManager::new(dir.path().join("tmp"));

        // Mimic collection takeout folder layout from view_io::run_takeout
        let takeout_dir = dir.path().join("takeout_col");
        let eqp_dir = takeout_dir.join("globalEQPData").join("E0001-AAA");
        fs::create_dir_all(&eqp_dir).unwrap();
        fs::write(
            takeout_dir.join("repoview-manifest.json"),
            br#"{"repoview":{"kind":"collection","name":"demo"}}"#,
        )
        .unwrap();
        fs::write(takeout_dir.join("Tables-meta.md"), b"# Tables-meta\n").unwrap();
        fs::write(eqp_dir.join("E0001-AAA-request-1.json"), br#"{"q":1}"#).unwrap();
        fs::write(eqp_dir.join("E0001-AAA-response-1.json"), br#"{"ok":true}"#).unwrap();

        let cfg = SessionInitConfig::with_directory("demo", &takeout_dir);
        let init = manager.init_session(cfg).unwrap();

        let bundle = init.staged_bundle_path.as_ref().unwrap();
        assert!(bundle.is_file());
        assert_eq!(init.manifest.status, SessionStatus::Staged);
        assert_eq!(init.manifest.staged_file_name.as_deref(), Some("bundle.zip"));

        let disk_size = bundle.metadata().unwrap().len();
        let (_, disk_sha) = compute_file_sha256_streaming(bundle).unwrap();
        assert_eq!(init.manifest.total_file_size, Some(disk_size));
        assert_eq!(init.manifest.file_checksum.as_deref(), Some(disk_sha.as_str()));

        // Verify zipped entries contain all expected files (normalizing separators across OS)
        let mut archive = ZipArchive::new(File::open(bundle).unwrap()).unwrap();
        let mut names: Vec<String> = (0..archive.len())
            .map(|i| archive.by_index(i).unwrap().name().replace('\\', "/"))
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "Tables-meta.md",
                "globalEQPData/E0001-AAA/E0001-AAA-request-1.json",
                "globalEQPData/E0001-AAA/E0001-AAA-response-1.json",
                "repoview-manifest.json",
            ]
        );
    }

    #[test]
    fn test_large_file_streaming_and_incremental_reader() {
        let dir = tempdir().unwrap();
        let manager = ShareSessionManager::new(dir.path().join("tmp"));

        // 3 MiB synthetic bundle (> STREAM_IO_BUFFER_BYTES = 64 KiB)
        let payload_len = 3 * 1024 * 1024 + 555;
        let source_zip = dir.path().join("large_bundle.zip");
        {
            let f = File::create(&source_zip).unwrap();
            let mut w = BufWriter::new(f);
            let block: Vec<u8> = (0..65536).map(|i| ((i * 31) % 251) as u8).collect();
            let mut remaining = payload_len;
            while remaining > 0 {
                let n = remaining.min(block.len());
                w.write_all(&block[..n]).unwrap();
                remaining -= n;
            }
            w.flush().unwrap();
        }

        let (expected_size, expected_hash) = compute_file_sha256_streaming(&source_zip).unwrap();
        assert_eq!(expected_size, payload_len as u64);

        // Deliberately pick a configurable chunk size distinct from both 16 KiB and 64 KiB
        let custom_chunk_size = 100_000;
        let mut cfg = SessionInitConfig::with_zip_file("large_col", &source_zip);
        cfg.chunk_size = Some(custom_chunk_size);

        let init = manager.init_session(cfg).unwrap();
        assert_eq!(init.manifest.chunk_size, custom_chunk_size);
        assert_eq!(init.manifest.total_file_size, Some(payload_len as u64));
        assert_eq!(init.manifest.file_checksum.as_deref(), Some(expected_hash.as_str()));

        let mut reader = manager
            .open_staged_bundle(&init.manifest.session_id)
            .unwrap();
        let mut reconstructed_hasher = Sha256::new();
        let mut total_slices = 0u32;
        let expected_slices = ShareManifest::calculate_total_chunks(expected_size, custom_chunk_size).unwrap();

        while let Some(slice) = reader.read_next_slice().unwrap() {
            assert_eq!(slice.chunk_index, total_slices);
            assert_eq!(slice.total_chunks, expected_slices);
            let expected_len = init.manifest.expected_chunk_len(slice.chunk_index).unwrap().unwrap();
            assert_eq!(slice.data.len(), expected_len);
            if slice.chunk_index + 1 < expected_slices {
                assert_eq!(slice.data.len(), custom_chunk_size);
                assert!(!slice.is_last);
            } else {
                assert!(slice.data.len() < custom_chunk_size);
                assert!(slice.is_last);
            }
            reconstructed_hasher.update(&slice.data);
            total_slices += 1;
        }

        assert_eq!(total_slices, expected_slices);
        assert_eq!(reader.bytes_read(), expected_size);
        assert_eq!(hex::encode(reconstructed_hasher.finalize()), expected_hash);
    }

    #[test]
    fn test_error_handling_and_rollback_on_bad_sources() {
        let dir = tempdir().unwrap();
        let tmp_root = dir.path().join("tmp");
        let manager = ShareSessionManager::new(&tmp_root);

        // 1. Missing zip source rolls back created folder
        let mut missing_cfg = SessionInitConfig::with_zip_file("col", dir.path().join("nope.zip"));
        missing_cfg.session_id = Some("rollback-missing-zip".to_string());
        let err = manager.init_session(missing_cfg).unwrap_err();
        assert!(matches!(err, ShareError::SourceInput(_)));
        assert!(!tmp_root.join("share_rollback-missing-zip").exists());

        // 2. Passing a file where Directory is expected rolls back
        let file_not_dir = dir.path().join("a_file.zip");
        fs::write(&file_not_dir, b"data").unwrap();
        let mut mismatch_cfg = SessionInitConfig::with_directory("col", &file_not_dir);
        mismatch_cfg.session_id = Some("rollback-mismatch".to_string());
        let err = manager.init_session(mismatch_cfg).unwrap_err();
        assert!(matches!(err, ShareError::SourceInput(_)));
        assert!(!tmp_root.join("share_rollback-mismatch").exists());

        // 3. Invalid session IDs / chunk size 0 / traversal blocked
        for bad in ["", ".", "..", "../escape", "a/b", "a\\b", "bad id", "bad\0id"] {
            let mut cfg = SessionInitConfig::new("col");
            cfg.session_id = Some(bad.to_string());
            assert!(manager.init_session(cfg).is_err());
            assert!(manager.cleanup_session(bad).is_err());
        }
        let mut zero_cfg = SessionInitConfig::new("col");
        zero_cfg.chunk_size = Some(0);
        assert!(matches!(manager.init_session(zero_cfg), Err(ShareError::InvalidChunkSize(0))));

        // 4. Directory creation blocked by regular file
        let blocker = dir.path().join("file_blocker");
        fs::write(&blocker, b"x").unwrap();
        assert!(matches!(
            ShareSessionManager::new(&blocker).init_session(SessionInitConfig::new("c")),
            Err(ShareError::Io(_))
        ));
    }

    #[test]
    fn test_deferred_stage_source_and_cleanup() {
        let dir = tempdir().unwrap();
        let manager = ShareSessionManager::new(dir.path().join("tmp"));

        let s1 = manager.init_session(SessionInitConfig::new("deferred")).unwrap();
        let s2 = manager.init_session(SessionInitConfig::new("sibling")).unwrap();
        assert!(matches!(
            manager.open_staged_bundle(&s1.manifest.session_id),
            Err(ShareError::NotStaged(_))
        ));

        let export_dir = dir.path().join("export");
        fs::create_dir_all(&export_dir).unwrap();
        fs::write(export_dir.join("repoview-manifest.json"), b"{}").unwrap();

        let updated = manager
            .stage_source(&s1.manifest.session_id, ShareSource::Directory(export_dir))
            .unwrap();
        assert_eq!(updated.status, SessionStatus::Staged);
        assert!(updated.total_file_size.unwrap() > 0);
        assert!(manager.open_staged_bundle(&s1.manifest.session_id).is_ok());

        // Cleanup removes only s1, keeping s2 untouched
        assert!(manager.cleanup_session(&s1.manifest.session_id).unwrap());
        assert!(!s1.session_dir.exists());
        assert!(s2.session_dir.exists());
        assert!(!manager.cleanup_session(&s1.manifest.session_id).unwrap());
    }

    #[test]
    fn test_cleanup_expired_sessions_only_sweeps_old_sessions() {
        let dir = tempdir().unwrap();
        let share_root = dir.path().join("share");
        let manager = ShareSessionManager::new(&share_root);

        let mut old_cfg = SessionInitConfig::new("old_col");
        old_cfg.session_id = Some("old-session".to_string());
        let old = manager.init_session(old_cfg).unwrap();

        let mut fresh_cfg = SessionInitConfig::new("fresh_col");
        fresh_cfg.session_id = Some("fresh-session".to_string());
        let fresh = manager.init_session(fresh_cfg).unwrap();

        // Backdate old-session manifest updated_at by 2 hours
        let mut old_manifest = old.manifest.clone();
        old_manifest.updated_at = (Utc::now() - chrono::Duration::hours(2)).to_rfc3339();
        manager
            .save_manifest_atomic("old-session", &old_manifest)
            .unwrap();

        // Unrelated directory without `share_` prefix must never be touched
        let unrelated = share_root.join("unrelated_dir");
        fs::create_dir_all(&unrelated).unwrap();

        let removed = manager.cleanup_expired_sessions(3600).unwrap();
        assert_eq!(removed, vec!["old-session".to_string()]);
        assert!(!old.session_dir.exists());
        assert!(fresh.session_dir.exists());
        assert!(unrelated.exists());
    }
}
