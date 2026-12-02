//! Chunk production and receiver-side reassembly for EDMS Share.
//!
//! # What this module owns
//!
//! **Source side (sending):**
//! - [`Chunk`]: A single payload slice with index, offset, byte data, and a
//!   per-chunk SHA-256 hex digest. This is the unit the Relay/WebRTC layer
//!   picks up and transmits — the wire framing format is NOT defined here.
//! - [`ChunkReader`]: Wraps [`StagedBundleReader`] and enriches each
//!   [`BundleSlice`] with a SHA-256 checksum, producing [`Chunk`] values one
//!   at a time without loading `bundle.zip` into RAM.
//!
//! **Destination side (receiving):**
//! - [`ChunkAssembler`]: Accepts chunks delivered in any order, writes each
//!   slice directly to its byte offset inside `{session_dir}/parts/bundle.incoming`
//!   while tracking arrived chunk indices in `received.bitmap` (avoiding thousands
//!   of separate `.part` files and per-chunk `sync_all()` flushes), and
//!   finalizes into `bundle.zip` with a single `sync_all()` at the end.
//! - [`ChunkStreamAssembler`]: Fast single-handle `BufWriter` receiver for
//!   in-process sequential/ordered streaming (e.g., WebRTC DataChannel), computing
//!   full-file SHA-256 on the fly with one `sync_all()` and atomic persist.
//! - [`AssemblyResult`]: Summary produced after successful reassembly,
//!   including the full-file SHA-256 that the caller must compare against
//!   the sender's [`ShareManifest::file_checksum`] before moving the ZIP to
//!   the import directory.
//!
//! # What this module does NOT own
//!
//! - WebRTC DataChannel framing, JSON control messages, or wire protocol.
//! - Chunk size selection — the caller sets `chunk_size` in
//!   [`SessionInitConfig`] and this module reads it from [`ShareManifest`].
//! - Moving the verified ZIP to `storage/imports/` — that belongs to the
//!   destination audit layer (Phase 7 / Mathew integration).
//!
//! # Chunk file naming convention
//!
//! Each received chunk part is written as:
//! ```text
//! {session_dir}/parts/chunk_{index:08}.part
//! ```
//! Zero-padded 8-digit index ensures `read_dir` and sort produce correct
//! sequential order on all platforms.

use crate::share::session::{BundleSlice, ShareError, ShareManifest, StagedBundleReader};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

// ── Constants ─────────────────────────────────────────────────────────────

/// Prefix for legacy chunk part files inside `parts/`.
pub const CHUNK_FILE_PREFIX: &str = "chunk_";
/// Extension for legacy chunk part files.
pub const CHUNK_FILE_EXT: &str = ".part";
/// Single staged incoming archive file inside `parts/`.
pub const INCOMING_BUNDLE_FILE: &str = "bundle.incoming";
/// Compact bitset file tracking arrived chunk indices inside `parts/`.
pub const RECEIVED_BITMAP_FILE: &str = "received.bitmap";
/// I/O buffer for buffered streaming and reassembly (64 KiB).
const REASSEMBLY_BUF_BYTES: usize = 64 * 1024;

// ── Chunk (source side) ───────────────────────────────────────────────────

/// A single payload chunk ready for transmission.
///
/// Produced by [`ChunkReader::read_next_chunk`]. The WebRTC Relay layer
/// reads these one at a time and transmits them to the destination. The wire
/// framing (JSON envelope vs. binary frame) is defined by the Relay, NOT here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    /// Zero-based sequential index of this chunk.
    pub index: u32,
    /// Total number of chunks the archive is split into.
    pub total_chunks: u32,
    /// Byte offset of this chunk within the original `bundle.zip`.
    pub offset: u64,
    /// Raw payload bytes (up to `manifest.chunk_size` bytes).
    pub data: Vec<u8>,
    /// Lowercase hex SHA-256 of `data` for per-chunk integrity verification.
    pub checksum: String,
    /// `true` for the last chunk (may be smaller than `chunk_size`).
    pub is_last: bool,
}

impl Chunk {
    /// Returns the chunk part filename used by [`ChunkAssembler`].
    pub fn part_filename(&self) -> String {
        chunk_part_filename(self.index)
    }
}

/// Returns the canonical filename for chunk index `index` inside `parts/`.
pub fn chunk_part_filename(index: u32) -> String {
    format!("{}{:08}{}", CHUNK_FILE_PREFIX, index, CHUNK_FILE_EXT)
}

// ── ChunkReader (source side) ─────────────────────────────────────────────

/// Wraps [`StagedBundleReader`] and enriches each slice with a per-chunk
/// SHA-256 checksum.
///
/// Calling code (the Relay IPC handler) loops over `read_next_chunk()` until
/// `Ok(None)` and ships each [`Chunk`] to the destination.
pub struct ChunkReader {
    inner: StagedBundleReader,
}

impl ChunkReader {
    /// Creates a `ChunkReader` from an already-opened [`StagedBundleReader`].
    pub fn new(inner: StagedBundleReader) -> Self {
        Self { inner }
    }

    /// Returns a reference to the manifest for the bundle being chunked.
    pub fn manifest(&self) -> &ShareManifest {
        self.inner.manifest()
    }

    /// Reads the next chunk from `bundle.zip`.
    ///
    /// Returns `Ok(None)` at EOF (all chunks consumed).
    /// Each call is O(`chunk_size`) in memory — `bundle.zip` is never fully
    /// loaded into RAM.
    pub fn read_next_chunk(&mut self) -> Result<Option<Chunk>, ShareError> {
        let slice: BundleSlice = match self.inner.read_next_slice()? {
            Some(s) => s,
            None => return Ok(None),
        };

        let checksum = sha256_of_bytes(&slice.data);

        Ok(Some(Chunk {
            index: slice.chunk_index,
            total_chunks: slice.total_chunks,
            offset: slice.offset,
            data: slice.data,
            checksum,
            is_last: slice.is_last,
        }))
    }

    /// Seeks directly to `chunk_index` in O(1) and returns that chunk with its
    /// SHA-256 checksum. Returns `Ok(None)` if `chunk_index >= total_chunks`.
    pub fn read_chunk_at(&mut self, chunk_index: u32) -> Result<Option<Chunk>, ShareError> {
        let slice: BundleSlice = match self.inner.read_slice_at(chunk_index)? {
            Some(s) => s,
            None => return Ok(None),
        };

        let checksum = sha256_of_bytes(&slice.data);

        Ok(Some(Chunk {
            index: slice.chunk_index,
            total_chunks: slice.total_chunks,
            offset: slice.offset,
            data: slice.data,
            checksum,
            is_last: slice.is_last,
        }))
    }

    /// Convenience: collects all chunks into a `Vec<Chunk>`.
    ///
    /// Intended for small bundles in tests only. For production, always
    /// stream chunk by chunk with `read_next_chunk`.
    #[cfg(test)]
    pub fn collect_all(&mut self) -> Result<Vec<Chunk>, ShareError> {
        let mut out = Vec::new();
        while let Some(chunk) = self.read_next_chunk()? {
            out.push(chunk);
        }
        Ok(out)
    }
}

// ── ChunkAssembler (destination side) ────────────────────────────────────

/// Destination-side receiver that accepts incoming chunks (in any order),
/// writes each slice directly to its byte offset inside `{parts_dir}/bundle.incoming`,
/// tracks arrived indices in `{parts_dir}/received.bitmap`, and finalizes into
/// `bundle.zip` with a single `sync_all()` at completion.
///
/// Avoiding thousands of individual `.part` files and per-chunk `sync_all()`
/// calls prevents Windows NTFS / filesystem lock bottlenecks while preserving
/// out-of-order delivery and resume support via `received.bitmap`.
pub struct ChunkAssembler {
    parts_dir: PathBuf,
    total_chunks: u32,
}

impl ChunkAssembler {
    /// Creates an assembler for the `parts/` directory of a session.
    ///
    /// `total_chunks` must match the sender's manifest value.
    pub fn new(parts_dir: impl AsRef<Path>, total_chunks: u32) -> Self {
        Self {
            parts_dir: parts_dir.as_ref().to_path_buf(),
            total_chunks,
        }
    }

    fn incoming_path(&self) -> PathBuf {
        self.parts_dir.join(INCOMING_BUNDLE_FILE)
    }

    fn bitmap_path(&self) -> PathBuf {
        self.parts_dir.join(RECEIVED_BITMAP_FILE)
    }

    /// Writes `chunk` at `chunk.offset` inside `parts/bundle.incoming` and marks
    /// `chunk.index` in `parts/received.bitmap` (no per-chunk `sync_all()`).
    ///
    /// Verifies the chunk's own SHA-256 before writing. Returns
    /// [`ShareError::ChecksumMismatch`] if the payload is corrupt.
    pub fn receive_chunk(&self, chunk: &Chunk) -> Result<(), ShareError> {
        if chunk.index >= self.total_chunks {
            return Err(ShareError::InvalidChunkIndex {
                index: chunk.index,
                total: self.total_chunks,
            });
        }

        let actual = sha256_of_bytes(&chunk.data);
        if actual != chunk.checksum {
            return Err(ShareError::ChecksumMismatch {
                expected: chunk.checksum.clone(),
                actual,
                context: format!("chunk {}", chunk.index),
            });
        }

        fs::create_dir_all(&self.parts_dir)?;

        let _lock = BitmapLockGuard::acquire(&self.parts_dir)?;
        let bitmap_path = self.bitmap_path();
        let mut bitmap = load_bitmap(&bitmap_path, self.total_chunks)?;

        // If this chunk already arrived (duplicate delivery), skip silently.
        if is_bit_set(&bitmap, chunk.index) {
            return Ok(());
        }

        let incoming_path = self.incoming_path();
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .open(&incoming_path)?;
        file.seek(SeekFrom::Start(chunk.offset))?;
        file.write_all(&chunk.data)?;

        set_bit(&mut bitmap, chunk.index);
        fs::write(&bitmap_path, &bitmap)?;

        Ok(())
    }

    /// Opens a fast single-handle buffered streaming receiver for ordered
    /// in-process transfers (e.g. WebRTC DataChannel), bypassing `bundle.incoming`
    /// re-reads and flushing with a single `sync_all()` at completion.
    pub fn open_stream(&self, output_path: impl AsRef<Path>) -> Result<ChunkStreamAssembler, ShareError> {
        ChunkStreamAssembler::new(&self.parts_dir, output_path, self.total_chunks)
    }

    /// Returns the sorted set of chunk indices that have been received so far.
    pub fn received_indices(&self) -> Result<Vec<u32>, ShareError> {
        let bitmap_path = self.bitmap_path();
        if !bitmap_path.exists() {
            return Ok(Vec::new());
        }
        let bitmap = load_bitmap(&bitmap_path, self.total_chunks)?;
        let mut indices = Vec::new();
        for idx in 0..self.total_chunks {
            if is_bit_set(&bitmap, idx) {
                indices.push(idx);
            }
        }
        Ok(indices)
    }

    /// Returns the number of chunks received so far.
    pub fn received_count(&self) -> Result<u32, ShareError> {
        Ok(self.received_indices()?.len() as u32)
    }

    /// Returns sorted chunk indices in `0..self.total_chunks` that have not yet
    /// been persisted, enabling targeted retransmission on resume.
    pub fn missing_indices(&self) -> Result<Vec<u32>, ShareError> {
        let bitmap_path = self.bitmap_path();
        if !bitmap_path.exists() {
            return Ok((0..self.total_chunks).collect());
        }
        let bitmap = load_bitmap(&bitmap_path, self.total_chunks)?;
        let mut missing = Vec::new();
        for idx in 0..self.total_chunks {
            if !is_bit_set(&bitmap, idx) {
                missing.push(idx);
            }
        }
        Ok(missing)
    }

    /// Returns `true` when every expected chunk has been received.
    pub fn is_complete(&self) -> Result<bool, ShareError> {
        Ok(self.received_count()? >= self.total_chunks)
    }

    /// Flushes `bundle.incoming` with a single `sync_all()`, verifies completeness,
    /// streams sequentially into `output_path`, and computes the full-file SHA-256.
    ///
    /// **Must only be called after [`is_complete`] returns `true`.**
    pub fn reassemble(&self, output_path: &Path) -> Result<AssemblyResult, ShareError> {
        let missing = self.missing_indices()?;
        if let Some(&first_missing) = missing.first() {
            let received = self.total_chunks - missing.len() as u32;
            return Err(ShareError::IncompleteAssembly {
                received,
                expected: first_missing.max(self.total_chunks).min(self.total_chunks),
            });
        }

        let incoming_path = self.incoming_path();
        let incoming_file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&incoming_path)
            .map_err(|_| ShareError::IncompleteAssembly {
                received: 0,
                expected: self.total_chunks,
            })?;
        // Single hardware flush for the entire incoming archive instead of per-chunk sync_all().
        incoming_file.sync_all()?;

        let mut reader = BufReader::with_capacity(REASSEMBLY_BUF_BYTES, incoming_file);
        let out_file = File::create(output_path)?;
        let mut writer = BufWriter::with_capacity(REASSEMBLY_BUF_BYTES, out_file);
        let mut hasher = Sha256::new();
        let mut total_bytes: u64 = 0;
        let mut buf = vec![0u8; REASSEMBLY_BUF_BYTES];

        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            writer.write_all(&buf[..n])?;
            hasher.update(&buf[..n]);
            total_bytes = total_bytes
                .checked_add(n as u64)
                .ok_or_else(|| ShareError::Overflow("reassembly byte counter".into()))?;
        }

        writer.flush()?;
        let out_file = writer
            .into_inner()
            .map_err(|e| ShareError::Io(e.into_error()))?;
        out_file.sync_all()?;

        let checksum = hex::encode(hasher.finalize());

        Ok(AssemblyResult {
            output_path: output_path.to_path_buf(),
            total_bytes,
            checksum,
            chunks_used: self.total_chunks,
        })
    }

    /// Deletes staged receiver artifacts (`bundle.incoming`, `received.bitmap`,
    /// and any legacy `chunk_*.part` files) from `parts/`.
    pub fn cleanup_parts(&self) -> Result<u32, ShareError> {
        if !self.parts_dir.exists() {
            return Ok(0);
        }
        let mut removed = 0u32;
        for entry in fs::read_dir(&self.parts_dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_string();
            let is_staged_artifact = name == INCOMING_BUNDLE_FILE
                || name == RECEIVED_BITMAP_FILE
                || (name.starts_with(CHUNK_FILE_PREFIX) && name.ends_with(CHUNK_FILE_EXT));
            if is_staged_artifact {
                fs::remove_file(entry.path())?;
                removed += 1;
            }
        }
        Ok(removed)
    }
}

/// Fast single-handle buffered streaming receiver supporting **both** sequential
/// ordered delivery (e.g. WebRTC `ordered: true` DataChannel) and mid-transfer
/// disconnect/resume via `{parts_dir}/bundle.incoming` + `{parts_dir}/received.bitmap`.
///
/// Writes all incoming slices through one kept-open 64 KiB `BufWriter`,
/// tracks received indices in memory during transfer (flushing the bitmap on
/// `checkpoint()` / `Drop`), executes `sync_all()` **once** on `finish()`, and
/// promotes the verified file directly to `output_path`.
pub struct ChunkStreamAssembler {
    incoming_path: PathBuf,
    bitmap_path: PathBuf,
    output_path: PathBuf,
    writer: Option<BufWriter<File>>,
    bitmap: Vec<u8>,
    total_chunks: u32,
    received_count: u32,
    cursor_pos: u64,
    total_bytes: u64,
    hasher: Option<Sha256>,
    finished: bool,
}

impl ChunkStreamAssembler {
    /// Opens (or resumes) a single buffered incoming file inside `staging_dir`
    /// destined for `output_path`.
    pub fn new(
        staging_dir: impl AsRef<Path>,
        output_path: impl AsRef<Path>,
        total_chunks: u32,
    ) -> Result<Self, ShareError> {
        let staging_dir = staging_dir.as_ref();
        fs::create_dir_all(staging_dir)?;
        let out_path = output_path.as_ref();
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)?;
        }

        let incoming_path = staging_dir.join(INCOMING_BUNDLE_FILE);
        let bitmap_path = staging_dir.join(RECEIVED_BITMAP_FILE);
        let bitmap = load_bitmap(&bitmap_path, total_chunks)?;
        let received_count = (0..total_chunks)
            .filter(|&idx| is_bit_set(&bitmap, idx))
            .count() as u32;

        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&incoming_path)?;

        // Strictly in-order hashing optimization applies on fresh transfers;
        // resumed/out-of-order streams compute full SHA-256 across bundle.incoming at finish().
        let is_fresh = received_count == 0;
        if is_fresh {
            file.set_len(0)?;
        }

        Ok(Self {
            incoming_path,
            bitmap_path,
            output_path: out_path.to_path_buf(),
            writer: Some(BufWriter::with_capacity(REASSEMBLY_BUF_BYTES, file)),
            bitmap,
            total_chunks,
            received_count,
            cursor_pos: if is_fresh { 0 } else { u64::MAX },
            total_bytes: 0,
            hasher: if is_fresh { Some(Sha256::new()) } else { None },
            finished: false,
        })
    }

    /// Returns chunk indices still needed before `finish()` can succeed (useful on resume).
    pub fn missing_indices(&self) -> Vec<u32> {
        (0..self.total_chunks)
            .filter(|&idx| !is_bit_set(&self.bitmap, idx))
            .collect()
    }

    /// Returns how many unique chunks have arrived so far.
    pub fn received_count(&self) -> u32 {
        self.received_count
    }

    /// Validates per-chunk SHA-256 and writes the slice into the single 64 KiB `BufWriter`
    /// (zero per-chunk file opens and zero per-chunk `sync_all()`).
    pub fn push_chunk(&mut self, chunk: &Chunk) -> Result<(), ShareError> {
        if chunk.index >= self.total_chunks {
            return Err(ShareError::InvalidChunkIndex {
                index: chunk.index,
                total: self.total_chunks,
            });
        }
        let actual = sha256_of_bytes(&chunk.data);
        if actual != chunk.checksum {
            return Err(ShareError::ChecksumMismatch {
                expected: chunk.checksum.clone(),
                actual,
                context: format!("chunk {}", chunk.index),
            });
        }

        if is_bit_set(&self.bitmap, chunk.index) {
            return Ok(());
        }

        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| ShareError::SourceInput("stream writer already closed".into()))?;

        if chunk.offset != self.cursor_pos {
            writer.seek(SeekFrom::Start(chunk.offset))?;
            self.hasher = None;
        }
        writer.write_all(&chunk.data)?;

        if let Some(h) = self.hasher.as_mut() {
            h.update(&chunk.data);
            self.total_bytes = self
                .total_bytes
                .checked_add(chunk.data.len() as u64)
                .ok_or_else(|| ShareError::Overflow("stream byte counter".into()))?;
        }

        self.cursor_pos = chunk.offset + chunk.data.len() as u64;
        set_bit(&mut self.bitmap, chunk.index);
        self.received_count += 1;
        Ok(())
    }

    /// Flushes buffered data and saves `received.bitmap` to disk so an interrupted
    /// transfer can resume later without re-sending already arrived chunks.
    pub fn checkpoint(&mut self) -> Result<(), ShareError> {
        if let Some(writer) = self.writer.as_mut() {
            writer.flush()?;
        }
        fs::write(&self.bitmap_path, &self.bitmap)?;
        Ok(())
    }

    /// Verifies completeness, flushes with a single `sync_all()`, confirms/computes
    /// full-file SHA-256, and promotes `bundle.incoming` to `output_path`.
    pub fn finish(mut self) -> Result<AssemblyResult, ShareError> {
        if self.received_count < self.total_chunks {
            let _ = self.checkpoint();
            return Err(ShareError::IncompleteAssembly {
                received: self.received_count,
                expected: self.total_chunks,
            });
        }

        let mut writer = self
            .writer
            .take()
            .ok_or_else(|| ShareError::SourceInput("stream writer already closed".into()))?;
        writer.flush()?;
        let mut file = writer
            .into_inner()
            .map_err(|e| ShareError::Io(e.into_error()))?;
        // Single hardware flush at transfer completion instead of per-chunk sync_all().
        file.sync_all()?;

        let (checksum, total_bytes) = if let Some(h) = self.hasher.take() {
            (hex::encode(h.finalize()), self.total_bytes)
        } else {
            file.seek(SeekFrom::Start(0))?;
            let mut reader = BufReader::with_capacity(REASSEMBLY_BUF_BYTES, &file);
            let mut h = Sha256::new();
            let mut bytes = 0u64;
            let mut buf = vec![0u8; REASSEMBLY_BUF_BYTES];
            loop {
                let n = reader.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
                bytes = bytes
                    .checked_add(n as u64)
                    .ok_or_else(|| ShareError::Overflow("stream byte counter".into()))?;
            }
            (hex::encode(h.finalize()), bytes)
        };
        drop(file);

        promote_file(&self.incoming_path, &self.output_path)?;
        let _ = fs::remove_file(&self.bitmap_path);
        self.finished = true;

        Ok(AssemblyResult {
            output_path: self.output_path.clone(),
            total_bytes,
            checksum,
            chunks_used: self.total_chunks,
        })
    }
}

impl Drop for ChunkStreamAssembler {
    fn drop(&mut self) {
        if !self.finished && self.received_count > 0 {
            let _ = self.checkpoint();
        }
    }
}

/// Summary returned by [`ChunkAssembler::reassemble`].
#[derive(Debug, Clone)]
pub struct AssemblyResult {
    /// Absolute path of the reassembled output file.
    pub output_path: PathBuf,
    /// Total byte size of the reassembled file.
    pub total_bytes: u64,
    /// Lowercase hex SHA-256 of the reassembled file.
    ///
    /// The caller MUST compare this against [`ShareManifest::file_checksum`]
    /// before moving the file to the import directory.
    pub checksum: String,
    /// Number of chunk parts that were joined.
    pub chunks_used: u32,
}

impl AssemblyResult {
    /// Returns `true` if `expected_checksum` matches the reassembled file.
    pub fn verify_against(&self, expected_checksum: &str) -> bool {
        self.checksum == expected_checksum
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────

fn sha256_of_bytes(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

fn bitmap_byte_len(total_chunks: u32) -> usize {
    (total_chunks as usize).div_ceil(8)
}

/// Lightweight RAII filesystem lock preventing concurrent `receive_chunk`
/// processes from racing on `received.bitmap`.
struct BitmapLockGuard {
    path: PathBuf,
}

impl BitmapLockGuard {
    fn acquire(parts_dir: &Path) -> Result<Self, ShareError> {
        let lock_path = parts_dir.join(".bitmap.lock");
        for _ in 0..200 {
            match OpenOptions::new().write(true).create_new(true).open(&lock_path) {
                Ok(_) => return Ok(Self { path: lock_path }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                Err(e) => return Err(ShareError::Io(e)),
            }
        }
        Err(ShareError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "timed out acquiring chunk bitmap lock",
        )))
    }
}

impl Drop for BitmapLockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Atomically renames `src` to `dst`, falling back to copy + remove across
/// filesystems or when overwriting on Windows.
fn promote_file(src: &Path, dst: &Path) -> Result<(), ShareError> {
    if dst.exists() {
        let _ = fs::remove_file(dst);
    }
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(_) => {
            fs::copy(src, dst)?;
            let out = File::open(dst)?;
            out.sync_all()?;
            let _ = fs::remove_file(src);
            Ok(())
        }
    }
}

fn load_bitmap(path: &Path, total_chunks: u32) -> Result<Vec<u8>, ShareError> {
    let expected = bitmap_byte_len(total_chunks);
    if !path.exists() {
        return Ok(vec![0u8; expected]);
    }
    let mut bytes = fs::read(path)?;
    bytes.resize(expected, 0);
    Ok(bytes)
}

fn is_bit_set(bitmap: &[u8], index: u32) -> bool {
    let byte_idx = (index / 8) as usize;
    let bit_mask = 1u8 << (index % 8);
    bitmap.get(byte_idx).is_some_and(|b| (b & bit_mask) != 0)
}

fn set_bit(bitmap: &mut [u8], index: u32) {
    let byte_idx = (index / 8) as usize;
    let bit_mask = 1u8 << (index % 8);
    if let Some(b) = bitmap.get_mut(byte_idx) {
        *b |= bit_mask;
    }
}

/// Parses `chunk_00000042.part` → `Some(42)`.
#[allow(dead_code)]
fn parse_chunk_index(name: &str) -> Option<u32> {
    let rest = name.strip_prefix(CHUNK_FILE_PREFIX)?;
    let digits = rest.strip_suffix(CHUNK_FILE_EXT)?;
    digits.parse::<u32>().ok()
}

// ── New ShareError variants (added in session.rs) ─────────────────────────
// The variants below are referenced here; they are declared in `session.rs`
// and listed at the bottom of this file as a reminder.
//
//   ChecksumMismatch { expected: String, actual: String, context: String }
//   InvalidChunkIndex { index: u32, total: u32 }
//   IncompleteAssembly { received: u32, expected: u32 }

// ── Tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::share::session::{
        SessionInitConfig, ShareSessionManager, compute_file_sha256_streaming,
    };
    use std::fs;
    use tempfile::tempdir;

    // ── helpers ───────────────────────────────────────────────────────────

    /// Build a session with a real ZIP bundle from raw bytes.
    fn setup_session_with_payload(payload: &[u8]) -> (tempfile::TempDir, String, ShareSessionManager) {
        let dir = tempdir().unwrap();
        let manager = ShareSessionManager::new(dir.path().join("share"));

        let zip_path = dir.path().join("src.zip");
        fs::write(&zip_path, payload).unwrap();

        let cfg = SessionInitConfig::with_zip_file("test_col", &zip_path);
        let init = manager.init_session(cfg).unwrap();
        (dir, init.manifest.session_id.clone(), manager)
    }

    fn make_payload(size: usize) -> Vec<u8> {
        (0..size).map(|i| (i % 251) as u8).collect()
    }

    // ── chunk_part_filename ───────────────────────────────────────────────

    #[test]
    fn chunk_filename_is_zero_padded_8_digits() {
        assert_eq!(chunk_part_filename(0), "chunk_00000000.part");
        assert_eq!(chunk_part_filename(42), "chunk_00000042.part");
        assert_eq!(chunk_part_filename(u32::MAX), "chunk_4294967295.part");
    }

    #[test]
    fn parse_chunk_index_roundtrip() {
        for idx in [0u32, 1, 100, 99999, u32::MAX] {
            let name = chunk_part_filename(idx);
            assert_eq!(parse_chunk_index(&name), Some(idx));
        }
    }

    #[test]
    fn parse_chunk_index_rejects_unrelated_files() {
        assert_eq!(parse_chunk_index("manifest.json"), None);
        assert_eq!(parse_chunk_index("bundle.zip"), None);
        assert_eq!(parse_chunk_index("chunk_abc.part"), None);
        assert_eq!(parse_chunk_index(".gitkeep"), None);
    }

    // ── ChunkReader ───────────────────────────────────────────────────────

    #[test]
    fn chunk_reader_produces_correct_checksums() {
        let payload = make_payload(3 * 1024 + 7); // slightly over 3 chunks at 1024 B
        let (_dir, session_id, manager) = setup_session_with_payload(&payload);

        // Re-open with 1024-byte chunks
        let sess_dir = manager.resolve_session_dir(&session_id).unwrap();
        let mut manifest = manager.load_manifest(&session_id).unwrap();
        manifest.chunk_size = 1024;
        // Recompute chunks using session total_file_size
        let total = manifest.total_file_size.unwrap();
        manifest.total_chunks = Some(crate::share::session::ShareManifest::calculate_total_chunks(total, 1024).unwrap());
        // We read straight from the bundle — just open it manually
        let bundle_path = sess_dir.join("bundle.zip");
        let reader = crate::share::session::StagedBundleReader::open_from_path(bundle_path, manifest).unwrap();
        let mut cr = ChunkReader::new(reader);
        let chunks = cr.collect_all().unwrap();

        for chunk in &chunks {
            let expected = sha256_of_bytes(&chunk.data);
            assert_eq!(chunk.checksum, expected, "chunk {} checksum wrong", chunk.index);
        }
    }

    #[test]
    fn chunk_reader_indices_are_sequential_and_last_is_flagged() {
        let payload = make_payload(5000);
        let (_dir, session_id, manager) = setup_session_with_payload(&payload);

        let sess_dir = manager.resolve_session_dir(&session_id).unwrap();
        let mut manifest = manager.load_manifest(&session_id).unwrap();
        manifest.chunk_size = 1024;
        let total = manifest.total_file_size.unwrap();
        manifest.total_chunks = Some(crate::share::session::ShareManifest::calculate_total_chunks(total, 1024).unwrap());
        let bundle_path = sess_dir.join("bundle.zip");
        let reader = crate::share::session::StagedBundleReader::open_from_path(bundle_path, manifest.clone()).unwrap();
        let mut cr = ChunkReader::new(reader);
        let chunks = cr.collect_all().unwrap();

        let total_expected = manifest.total_chunks.unwrap();
        assert_eq!(chunks.len() as u32, total_expected);
        for (i, chunk) in chunks.iter().enumerate() {
            assert_eq!(chunk.index, i as u32);
            assert_eq!(chunk.total_chunks, total_expected);
            if i + 1 < chunks.len() {
                assert!(!chunk.is_last, "chunk {i} should not be last");
            } else {
                assert!(chunk.is_last, "last chunk should be flagged");
            }
        }
    }

    // ── ChunkAssembler ────────────────────────────────────────────────────

    #[test]
    fn receive_and_reassemble_roundtrip() {
        let payload = make_payload(10_000);
        let (_dir, session_id, manager) = setup_session_with_payload(&payload);

        let sess_dir = manager.resolve_session_dir(&session_id).unwrap();
        let parts_dir = sess_dir.join("parts");
        let mut manifest = manager.load_manifest(&session_id).unwrap();
        manifest.chunk_size = 1024;
        let total = manifest.total_file_size.unwrap();
        manifest.total_chunks = Some(
            crate::share::session::ShareManifest::calculate_total_chunks(total, 1024).unwrap(),
        );
        let bundle_path = sess_dir.join("bundle.zip");
        let (original_size, original_checksum) =
            compute_file_sha256_streaming(&bundle_path).unwrap();

        // Source: collect all chunks
        let reader =
            crate::share::session::StagedBundleReader::open_from_path(bundle_path.clone(), manifest.clone())
                .unwrap();
        let mut cr = ChunkReader::new(reader);
        let chunks = cr.collect_all().unwrap();
        let total_chunks = chunks.len() as u32;

        // Destination: receive all chunks (in reverse order to test ordering)
        let assembler = ChunkAssembler::new(&parts_dir, total_chunks);
        for chunk in chunks.iter().rev() {
            assembler.receive_chunk(chunk).unwrap();
        }

        assert!(assembler.is_complete().unwrap());
        assert_eq!(assembler.received_count().unwrap(), total_chunks);

        // Reassemble
        let out_path = sess_dir.join("reassembled.zip");
        let result = assembler.reassemble(&out_path).unwrap();

        assert_eq!(result.total_bytes, original_size);
        assert_eq!(result.checksum, original_checksum);
        assert!(result.verify_against(&original_checksum));
        assert_eq!(result.chunks_used, total_chunks);

        // The reassembled file must be byte-identical to the original bundle.zip
        let reassembled_bytes = fs::read(&out_path).unwrap();
        let original_bytes = fs::read(&bundle_path).unwrap();
        assert_eq!(reassembled_bytes, original_bytes);
    }

    #[test]
    fn receive_duplicate_chunk_is_idempotent() {
        let dir = tempdir().unwrap();
        let parts_dir = dir.path().join("parts");
        fs::create_dir_all(&parts_dir).unwrap();

        let data = make_payload(512);
        let checksum = sha256_of_bytes(&data);
        let chunk = Chunk {
            index: 0,
            total_chunks: 1,
            offset: 0,
            data: data.clone(),
            checksum: checksum.clone(),
            is_last: true,
        };

        let assembler = ChunkAssembler::new(&parts_dir, 1);
        assembler.receive_chunk(&chunk).unwrap();
        assembler.receive_chunk(&chunk).unwrap(); // duplicate — must not error or corrupt

        assert!(parts_dir.join(INCOMING_BUNDLE_FILE).exists());
        assert!(parts_dir.join(RECEIVED_BITMAP_FILE).exists());
        assert_eq!(assembler.received_count().unwrap(), 1);
        let stored = fs::read(parts_dir.join(INCOMING_BUNDLE_FILE)).unwrap();
        assert_eq!(stored, data);
    }

    #[test]
    fn receive_corrupt_chunk_returns_checksum_mismatch() {
        let dir = tempdir().unwrap();
        let parts_dir = dir.path().join("parts");
        let assembler = ChunkAssembler::new(&parts_dir, 2);

        let chunk = Chunk {
            index: 0,
            total_chunks: 2,
            offset: 0,
            data: b"good data".to_vec(),
            checksum: "badhash".to_string(), // deliberately wrong
            is_last: false,
        };
        let err = assembler.receive_chunk(&chunk).unwrap_err();
        assert!(matches!(err, ShareError::ChecksumMismatch { .. }));
    }

    #[test]
    fn receive_out_of_range_index_returns_error() {
        let dir = tempdir().unwrap();
        let parts_dir = dir.path().join("parts");
        let assembler = ChunkAssembler::new(&parts_dir, 3);

        let data = make_payload(100);
        let checksum = sha256_of_bytes(&data);
        let chunk = Chunk {
            index: 99, // out of range
            total_chunks: 3,
            offset: 0,
            data,
            checksum,
            is_last: false,
        };
        let err = assembler.receive_chunk(&chunk).unwrap_err();
        assert!(matches!(err, ShareError::InvalidChunkIndex { .. }));
    }

    #[test]
    fn reassemble_with_missing_chunk_returns_incomplete() {
        let dir = tempdir().unwrap();
        let parts_dir = dir.path().join("parts");
        let assembler = ChunkAssembler::new(&parts_dir, 3);

        // Only write chunks 0 and 2 — skip chunk 1
        for idx in [0u32, 2] {
            let data = make_payload(100);
            let checksum = sha256_of_bytes(&data);
            let chunk = Chunk {
                index: idx,
                total_chunks: 3,
                offset: 0,
                data,
                checksum,
                is_last: idx == 2,
            };
            assembler.receive_chunk(&chunk).unwrap();
        }

        assert!(!assembler.is_complete().unwrap());
        let out = dir.path().join("out.zip");
        let err = assembler.reassemble(&out).unwrap_err();
        assert!(matches!(err, ShareError::IncompleteAssembly { .. }));
    }

    #[test]
    fn cleanup_parts_removes_only_part_files() {
        let dir = tempdir().unwrap();
        let parts_dir = dir.path().join("parts");
        fs::create_dir_all(&parts_dir).unwrap();

        // Write staged incoming artifacts, a legacy part file, and an unrelated file
        fs::write(parts_dir.join(INCOMING_BUNDLE_FILE), b"data").unwrap();
        fs::write(parts_dir.join(RECEIVED_BITMAP_FILE), b"\x01").unwrap();
        fs::write(parts_dir.join("chunk_00000000.part"), b"legacy").unwrap();
        fs::write(parts_dir.join("other.txt"), b"keep me").unwrap();

        let assembler = ChunkAssembler::new(&parts_dir, 1);
        let removed = assembler.cleanup_parts().unwrap();
        assert_eq!(removed, 3);
        assert!(!parts_dir.join(INCOMING_BUNDLE_FILE).exists());
        assert!(!parts_dir.join(RECEIVED_BITMAP_FILE).exists());
        assert!(!parts_dir.join("chunk_00000000.part").exists());
        assert!(parts_dir.join("other.txt").exists());
    }

    #[test]
    fn received_indices_empty_when_no_parts_dir() {
        let dir = tempdir().unwrap();
        let assembler = ChunkAssembler::new(dir.path().join("parts"), 5);
        assert_eq!(assembler.received_indices().unwrap(), Vec::<u32>::new());
        assert!(!assembler.is_complete().unwrap());
    }

    #[test]
    fn large_payload_roundtrip_preserves_every_byte() {
        // 3 MiB split into default 64 KiB chunks
        let payload = make_payload(3 * 1024 * 1024);
        let (_dir, session_id, manager) = setup_session_with_payload(&payload);

        let sess_dir = manager.resolve_session_dir(&session_id).unwrap();
        let parts_dir = sess_dir.join("parts");
        let manifest = manager.load_manifest(&session_id).unwrap();
        let bundle_path = sess_dir.join("bundle.zip");
        let (original_size, original_checksum) =
            compute_file_sha256_streaming(&bundle_path).unwrap();

        let reader =
            crate::share::session::StagedBundleReader::open_from_path(bundle_path, manifest.clone())
                .unwrap();
        let mut cr = ChunkReader::new(reader);
        let chunks = cr.collect_all().unwrap();
        let total_chunks = chunks.len() as u32;

        let assembler = ChunkAssembler::new(&parts_dir, total_chunks);
        for chunk in &chunks {
            assembler.receive_chunk(chunk).unwrap();
        }

        let out_path = sess_dir.join("rebuilt.zip");
        let result = assembler.reassemble(&out_path).unwrap();

        assert_eq!(result.total_bytes, original_size);
        assert!(result.verify_against(&original_checksum));
    }

    #[test]
    fn assembly_result_verify_against_rejects_wrong_hash() {
        let result = AssemblyResult {
            output_path: PathBuf::from("/tmp/test.zip"),
            total_bytes: 1000,
            checksum: "abc123".to_string(),
            chunks_used: 5,
        };
        assert!(result.verify_against("abc123"));
        assert!(!result.verify_against("wrong"));
        assert!(!result.verify_against(""));
    }

    #[test]
    fn chunk_reader_read_chunk_at_seeks_in_any_order() {
        let payload = make_payload(80_000); // > 2 x 32 KiB default chunks -> 3 chunks
        let (_dir, session_id, manager) = setup_session_with_payload(&payload);
        let sess_dir = manager.resolve_session_dir(&session_id).unwrap();
        let manifest = manager.load_manifest(&session_id).unwrap();
        let bundle_path = sess_dir.join("bundle.zip");

        let mut sequential = ChunkReader::new(
            crate::share::session::StagedBundleReader::open_from_path(&bundle_path, manifest.clone())
                .unwrap(),
        );
        let expected = sequential.collect_all().unwrap();
        assert_eq!(expected.len(), 3);

        let mut random_reader = ChunkReader::new(
            crate::share::session::StagedBundleReader::open_from_path(&bundle_path, manifest)
                .unwrap(),
        );

        // Read in arbitrary order: last -> first -> middle -> out-of-range
        assert_eq!(random_reader.read_chunk_at(2).unwrap().unwrap(), expected[2]);
        assert_eq!(random_reader.read_chunk_at(0).unwrap().unwrap(), expected[0]);
        assert_eq!(random_reader.read_chunk_at(1).unwrap().unwrap(), expected[1]);
        assert!(random_reader.read_chunk_at(3).unwrap().is_none());
    }

    #[test]
    fn missing_indices_tracks_gaps_and_completion() {
        let payload = make_payload(80_000); // 3 chunks at default 32 KiB
        let (_dir, session_id, manager) = setup_session_with_payload(&payload);
        let sess_dir = manager.resolve_session_dir(&session_id).unwrap();
        let manifest = manager.load_manifest(&session_id).unwrap();
        let bundle_path = sess_dir.join("bundle.zip");

        let mut cr = ChunkReader::new(
            crate::share::session::StagedBundleReader::open_from_path(bundle_path, manifest)
                .unwrap(),
        );
        let chunks = cr.collect_all().unwrap();
        assert_eq!(chunks.len(), 3);

        let parts_dir = sess_dir.join("parts");
        let assembler = ChunkAssembler::new(&parts_dir, 3);
        assert_eq!(assembler.missing_indices().unwrap(), vec![0, 1, 2]);

        assembler.receive_chunk(&chunks[2]).unwrap();
        assembler.receive_chunk(&chunks[0]).unwrap();
        assert_eq!(assembler.missing_indices().unwrap(), vec![1]);

        assembler.receive_chunk(&chunks[1]).unwrap();
        assert!(assembler.missing_indices().unwrap().is_empty());
        assert!(assembler.is_complete().unwrap());
    }

    #[test]
    fn stream_assembler_writes_single_buffered_file_and_verifies_sha256() {
        let payload = make_payload(140_000);
        let (_dir, session_id, manager) = setup_session_with_payload(&payload);
        let sess_dir = manager.resolve_session_dir(&session_id).unwrap();
        let manifest = manager.load_manifest(&session_id).unwrap();
        let bundle_path = sess_dir.join("bundle.zip");
        let (original_size, original_checksum) =
            compute_file_sha256_streaming(&bundle_path).unwrap();

        let mut cr = ChunkReader::new(
            crate::share::session::StagedBundleReader::open_from_path(&bundle_path, manifest)
                .unwrap(),
        );
        let chunks = cr.collect_all().unwrap();
        let total_chunks = chunks.len() as u32;

        let out_path = sess_dir.join("streamed.zip");
        let assembler = ChunkAssembler::new(sess_dir.join("parts"), total_chunks);
        let mut stream = assembler.open_stream(&out_path).unwrap();
        for chunk in &chunks {
            stream.push_chunk(chunk).unwrap();
        }
        let res = stream.finish().unwrap();

        assert_eq!(res.total_bytes, original_size);
        assert!(res.verify_against(&original_checksum));
        assert_eq!(fs::read(&out_path).unwrap(), fs::read(&bundle_path).unwrap());
    }

    #[test]
    fn stream_assembler_checkpoints_and_resumes_after_disconnect() {
        let payload = make_payload(180_000); // multi-chunk at 32 KiB default
        let (_dir, session_id, manager) = setup_session_with_payload(&payload);
        let sess_dir = manager.resolve_session_dir(&session_id).unwrap();
        let parts_dir = sess_dir.join("parts");
        let manifest = manager.load_manifest(&session_id).unwrap();
        let bundle_path = sess_dir.join("bundle.zip");
        let (original_size, original_checksum) =
            compute_file_sha256_streaming(&bundle_path).unwrap();

        let mut cr = ChunkReader::new(
            crate::share::session::StagedBundleReader::open_from_path(&bundle_path, manifest)
                .unwrap(),
        );
        let chunks = cr.collect_all().unwrap();
        let total_chunks = chunks.len() as u32;
        assert!(total_chunks >= 4, "expected at least 4 chunks");

        let out_path = sess_dir.join("resumed.zip");
        let split = total_chunks as usize / 2;

        // First session: deliver first half then simulate unexpected disconnect (Drop)
        {
            let assembler = ChunkAssembler::new(&parts_dir, total_chunks);
            let mut stream = assembler.open_stream(&out_path).unwrap();
            for chunk in &chunks[..split] {
                stream.push_chunk(chunk).unwrap();
            }
            assert_eq!(stream.received_count(), split as u32);
        }

        // Second session: reopen stream, verify only second half is missing, finish
        let assembler = ChunkAssembler::new(&parts_dir, total_chunks);
        let missing = assembler.missing_indices().unwrap();
        assert_eq!(missing, (split as u32..total_chunks).collect::<Vec<_>>());

        let mut resumed_stream = assembler.open_stream(&out_path).unwrap();
        assert_eq!(resumed_stream.missing_indices(), missing);
        for idx in missing {
            resumed_stream.push_chunk(&chunks[idx as usize]).unwrap();
        }
        let res = resumed_stream.finish().unwrap();

        assert_eq!(res.total_bytes, original_size);
        assert!(res.verify_against(&original_checksum));
        assert_eq!(fs::read(&out_path).unwrap(), fs::read(&bundle_path).unwrap());
    }
}
