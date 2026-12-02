//! Per-transfer identity record and lifecycle state machine.
//!
//! Each EDMS Share transfer gets a unique [`TransferId`] and an isolated
//! [`TransferRecord`] persisted on disk at
//! `{session_dir}/transfer_state.json`.
//!
//! Because `edms-child` spawns a fresh OS process per IPC call, **no
//! in-memory state survives between calls**.  Every mutation loads the
//! record from disk, updates it, and writes it back atomically.
//!
//! # State machine
//!
//! ```text
//! Created
//!   └─► Aggregating  (source EQP/collection data being gathered)
//!         └─► Staged      (bundle.zip written + checksummed)
//!               └─► Chunking    (slices being queued)
//!                     └─► Transferring  (chunks in-flight to peer)
//!                           └─► Assembling   (receiver writing parts/)
//!                                 └─► Verifying    (SHA-256 check on receiver)
//!                                       ├─► Importing   (moving ZIP to imports/)
//!                                       │     └─► Completed ✔
//!                                       └─► Failed ✘  (any stage)
//! ```
//!
//! Transitions always go forward except for `Failed`, which can be reached
//! from any stage.

use crate::share::session::ShareError;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;
use uuid::Uuid;

/// File inside the session directory that persists transfer state.
pub const TRANSFER_STATE_FILE: &str = "transfer_state.json";

// ── Transfer identity ─────────────────────────────────────────────────────

/// Opaque unique identifier for a single transfer.
///
/// Wraps a UUID v4 string.  Use [`TransferId::new`] to generate one.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TransferId(pub String);

impl TransferId {
    /// Generates a fresh UUID v4 transfer identifier.
    pub fn new() -> Self {
        Self(Uuid::new_v4().to_string())
    }

    /// Returns the inner string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Parses a transfer ID from a string (accepts any non-empty string).
    pub fn from_str(s: &str) -> Result<Self, String> {
        if s.is_empty() {
            return Err("transfer_id must not be empty".to_string());
        }
        Ok(Self(s.to_string()))
    }
}

impl Default for TransferId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for TransferId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

// ── Transfer status ───────────────────────────────────────────────────────

/// 11-state lifecycle for a share transfer.
///
/// Sending all chunks does **not** mean the transfer completed.
/// `Completed` is reached only after the destination has verified integrity,
/// run auditing, and successfully placed the ZIP in its import directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferStatus {
    /// Record created; aggregation not yet started.
    Created,
    /// Source EQP / collection data being gathered into staging directory.
    Aggregating,
    /// `bundle.zip` has been written, checksummed, and chunk count computed.
    Staged,
    /// Chunk slices are being generated from `bundle.zip`.
    Chunking,
    /// Chunks are being sent to the destination peer.
    Transferring,
    /// Destination is reassembling chunk parts into a single file.
    Assembling,
    /// Destination is verifying the full-file SHA-256 checksum.
    Verifying,
    /// Destination is moving the verified ZIP into its import directory.
    Importing,
    /// ZIP has been placed in import directory; transfer is complete.
    Completed,
    /// An unrecoverable error occurred at any stage.
    Failed,
}

impl TransferStatus {
    /// Returns `true` if no further progress is possible.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed)
    }

    /// Returns `true` if `next` is a valid forward transition from `self`.
    ///
    /// `Failed` is always reachable from any non-terminal state.
    pub fn can_advance_to(self, next: Self) -> bool {
        if self.is_terminal() {
            return false;
        }
        if next == Self::Failed {
            return true;
        }
        use TransferStatus::*;
        matches!(
            (self, next),
            (Created, Aggregating)
                | (Created, Staged)      // source already staged at init time
                | (Aggregating, Staged)
                | (Staged, Chunking)
                | (Chunking, Transferring)
                | (Transferring, Assembling)
                | (Assembling, Verifying)
                | (Verifying, Importing)
                | (Importing, Completed)
        )
    }
}

impl std::str::FromStr for TransferStatus {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "created" => Ok(Self::Created),
            "aggregating" => Ok(Self::Aggregating),
            "staged" => Ok(Self::Staged),
            "chunking" => Ok(Self::Chunking),
            "transferring" => Ok(Self::Transferring),
            "assembling" => Ok(Self::Assembling),
            "verifying" => Ok(Self::Verifying),
            "importing" => Ok(Self::Importing),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            other => Err(format!("unknown TransferStatus: '{other}'")),
        }
    }
}

// ── Transfer record ───────────────────────────────────────────────────────

/// Full identity and progress record for one share transfer.
///
/// Persisted as `transfer_state.json` inside the session directory so that
/// independent `edms-child` processes can read and update it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferRecord {
    /// Unique transfer identifier (UUID v4).
    pub transfer_id: TransferId,

    /// Session identifier this transfer belongs to.
    pub session_id: String,

    /// Human-readable name of the collection or snapshot being shared.
    pub collection_name: String,

    /// EDMS instance ID of the sender.
    pub source_edms_id: String,

    /// EDMS instance ID of the intended receiver.
    pub destination_edms_id: String,

    /// RFC 3339 timestamp of when this record was created.
    pub created_at: String,

    /// RFC 3339 timestamp of the most recent state update.
    pub updated_at: String,

    /// Current lifecycle state.
    pub status: TransferStatus,

    /// Total compressed archive size in bytes (set after staging).
    pub total_archive_size: Option<u64>,

    /// Total number of chunks the archive is split into (set after staging).
    pub total_chunk_count: Option<u32>,

    /// Number of chunks that have been generated from `bundle.zip`.
    pub chunks_generated: u32,

    /// Number of chunks that have been sent to the destination.
    pub chunks_sent: u32,

    /// Number of chunks the destination has acknowledged receiving.
    pub chunks_acknowledged: u32,

    /// Number of chunks the destination has verified (checksum OK).
    pub chunks_verified: u32,

    /// SHA-256 hex digest of `bundle.zip` (set after staging).
    pub archive_checksum: Option<String>,

    /// Human-readable description of the most recent error, if any.
    pub error_message: Option<String>,

    /// RFC 3339 timestamp of when the transfer completed or failed.
    pub completed_at: Option<String>,
}

impl TransferRecord {
    /// Creates a new record in [`TransferStatus::Created`] state.
    pub fn new(
        session_id: impl Into<String>,
        collection_name: impl Into<String>,
        source_edms_id: impl Into<String>,
        destination_edms_id: impl Into<String>,
    ) -> Self {
        let now = Utc::now().to_rfc3339();
        Self {
            transfer_id: TransferId::new(),
            session_id: session_id.into(),
            collection_name: collection_name.into(),
            source_edms_id: source_edms_id.into(),
            destination_edms_id: destination_edms_id.into(),
            created_at: now.clone(),
            updated_at: now,
            status: TransferStatus::Created,
            total_archive_size: None,
            total_chunk_count: None,
            chunks_generated: 0,
            chunks_sent: 0,
            chunks_acknowledged: 0,
            chunks_verified: 0,
            archive_checksum: None,
            error_message: None,
            completed_at: None,
        }
    }

    /// Attempts to advance the lifecycle to `next_status`.
    ///
    /// Returns `Err` if the transition is invalid or the current state is
    /// already terminal, so callers never accidentally regress a record.
    pub fn advance(&mut self, next_status: TransferStatus) -> Result<(), ShareError> {
        if !self.status.can_advance_to(next_status) {
            return Err(ShareError::InvalidTransition {
                from: format!("{:?}", self.status),
                to: format!("{:?}", next_status),
            });
        }
        self.status = next_status;
        self.updated_at = Utc::now().to_rfc3339();
        if next_status.is_terminal() {
            self.completed_at = Some(self.updated_at.clone());
        }
        Ok(())
    }

    /// Marks the transfer as `Failed` with a human-readable message.
    ///
    /// Never returns an error — any non-terminal transfer can always fail.
    /// If already terminal, the call is a no-op.
    pub fn fail(&mut self, reason: impl Into<String>) {
        if self.status.is_terminal() {
            return;
        }
        let now = Utc::now().to_rfc3339();
        self.status = TransferStatus::Failed;
        self.error_message = Some(reason.into());
        self.updated_at = now.clone();
        self.completed_at = Some(now);
    }

    /// Sets archive metadata after `bundle.zip` has been created.
    pub fn set_archive_meta(&mut self, size: u64, checksum: impl Into<String>, chunk_count: u32) {
        self.total_archive_size = Some(size);
        self.archive_checksum = Some(checksum.into());
        self.total_chunk_count = Some(chunk_count);
        self.updated_at = Utc::now().to_rfc3339();
    }

    /// Increments `chunks_generated` by `n`.
    pub fn add_chunks_generated(&mut self, n: u32) {
        self.chunks_generated = self.chunks_generated.saturating_add(n);
        self.updated_at = Utc::now().to_rfc3339();
    }

    /// Increments `chunks_sent` by `n`.
    pub fn add_chunks_sent(&mut self, n: u32) {
        self.chunks_sent = self.chunks_sent.saturating_add(n);
        self.updated_at = Utc::now().to_rfc3339();
    }

    /// Increments `chunks_acknowledged` by `n`.
    pub fn add_chunks_acknowledged(&mut self, n: u32) {
        self.chunks_acknowledged = self.chunks_acknowledged.saturating_add(n);
        self.updated_at = Utc::now().to_rfc3339();
    }

    /// Increments `chunks_verified` by `n`.
    pub fn add_chunks_verified(&mut self, n: u32) {
        self.chunks_verified = self.chunks_verified.saturating_add(n);
        self.updated_at = Utc::now().to_rfc3339();
    }

    /// Returns `true` if all chunks have been acknowledged by the destination.
    ///
    /// Note: this does **not** mean the transfer completed — acknowledgement
    /// is only receipt confirmation, not integrity or audit success.
    pub fn all_chunks_acknowledged(&self) -> bool {
        self.total_chunk_count
            .map(|total| self.chunks_acknowledged >= total)
            .unwrap_or(false)
    }

    /// Returns `true` if all chunks have been verified by the destination.
    pub fn all_chunks_verified(&self) -> bool {
        self.total_chunk_count
            .map(|total| self.chunks_verified >= total)
            .unwrap_or(false)
    }
}

// ── Disk persistence ──────────────────────────────────────────────────────

/// Manages on-disk [`TransferRecord`] lifecycle inside a session directory.
///
/// Every method is stateless — it reads from and writes to
/// `{session_dir}/transfer_state.json` atomically.
pub struct TransferStore {
    session_dir: PathBuf,
}

impl TransferStore {
    /// Creates a store bound to `session_dir`.
    ///
    /// The directory must already exist (created by [`ShareSessionManager`]).
    pub fn new(session_dir: impl AsRef<Path>) -> Self {
        Self {
            session_dir: session_dir.as_ref().to_path_buf(),
        }
    }

    fn state_path(&self) -> PathBuf {
        self.session_dir.join(TRANSFER_STATE_FILE)
    }

    /// Persists `record` to disk atomically via a temp file + rename.
    pub fn save(&self, record: &TransferRecord) -> Result<(), ShareError> {
        let path = self.state_path();
        let mut tmp = NamedTempFile::new_in(&self.session_dir)?;
        {
            let mut writer = BufWriter::new(tmp.as_file_mut());
            serde_json::to_writer_pretty(&mut writer, record)?;
            writer.write_all(b"\n")?;
            writer.flush()?;
        }
        tmp.as_file().sync_all()?;
        tmp.persist(&path)
            .map_err(|e| ShareError::Persist(e.to_string()))?;
        Ok(())
    }

    /// Loads the transfer record from disk.
    pub fn load(&self) -> Result<TransferRecord, ShareError> {
        let path = self.state_path();
        if !path.exists() {
            return Err(ShareError::SessionNotFound(
                self.session_dir.display().to_string(),
            ));
        }
        let file = File::open(&path)?;
        let reader = BufReader::new(file);
        Ok(serde_json::from_reader(reader)?)
    }

    /// Creates a fresh [`TransferRecord`], saves it, and returns it.
    pub fn create(
        &self,
        session_id: impl Into<String>,
        collection_name: impl Into<String>,
        source_edms_id: impl Into<String>,
        destination_edms_id: impl Into<String>,
    ) -> Result<TransferRecord, ShareError> {
        let record = TransferRecord::new(
            session_id,
            collection_name,
            source_edms_id,
            destination_edms_id,
        );
        self.save(&record)?;
        Ok(record)
    }

    /// Loads the record, applies `update`, saves it back, and returns the updated copy.
    ///
    /// This is the standard read-modify-write cycle used by all IPC handlers.
    pub fn update<F>(&self, update: F) -> Result<TransferRecord, ShareError>
    where
        F: FnOnce(&mut TransferRecord) -> Result<(), ShareError>,
    {
        let mut record = self.load()?;
        update(&mut record)?;
        self.save(&record)?;
        Ok(record)
    }

    /// Checks whether a `transfer_state.json` already exists in this session.
    pub fn exists(&self) -> bool {
        self.state_path().exists()
    }

    /// Deletes `transfer_state.json` from the session directory.
    ///
    /// Used by cleanup; the outer [`ShareSessionManager::cleanup_session`]
    /// removes the entire directory tree including this file.
    pub fn delete(&self) -> Result<(), ShareError> {
        let path = self.state_path();
        if path.exists() {
            fs::remove_file(&path)?;
        }
        Ok(())
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn make_record() -> TransferRecord {
        TransferRecord::new("sess-01", "payments_v2", "edms-src-001", "edms-dst-002")
    }

    // ── TransferId ────────────────────────────────────────────────────────

    #[test]
    fn transfer_id_is_unique() {
        let a = TransferId::new();
        let b = TransferId::new();
        assert_ne!(a, b);
        assert!(!a.as_str().is_empty());
    }

    #[test]
    fn transfer_id_display_matches_inner() {
        let id = TransferId::new();
        assert_eq!(id.to_string(), id.0);
    }

    // ── TransferStatus state machine ──────────────────────────────────────

    #[test]
    fn happy_path_full_advance() {
        use TransferStatus::*;
        let path = [
            Created,
            Aggregating,
            Staged,
            Chunking,
            Transferring,
            Assembling,
            Verifying,
            Importing,
            Completed,
        ];
        for window in path.windows(2) {
            assert!(
                window[0].can_advance_to(window[1]),
                "{:?} -> {:?} should be valid",
                window[0],
                window[1]
            );
        }
    }

    #[test]
    fn skip_aggregating_allowed_when_already_staged() {
        // Source already staged at session init time
        assert!(TransferStatus::Created.can_advance_to(TransferStatus::Staged));
    }

    #[test]
    fn failed_reachable_from_any_non_terminal() {
        use TransferStatus::*;
        for s in [
            Created,
            Aggregating,
            Staged,
            Chunking,
            Transferring,
            Assembling,
            Verifying,
            Importing,
        ] {
            assert!(s.can_advance_to(Failed), "{s:?} should be able to fail");
        }
    }

    #[test]
    fn no_regression_from_terminal() {
        use TransferStatus::*;
        for terminal in [Completed, Failed] {
            for next in [Created, Aggregating, Staged, Chunking, Transferring] {
                assert!(
                    !terminal.can_advance_to(next),
                    "{terminal:?} -> {next:?} should be blocked"
                );
            }
        }
    }

    #[test]
    fn backward_transition_blocked() {
        assert!(
            !TransferStatus::Transferring.can_advance_to(TransferStatus::Staged)
        );
        assert!(
            !TransferStatus::Verifying.can_advance_to(TransferStatus::Chunking)
        );
    }

    // ── TransferRecord mutations ──────────────────────────────────────────

    #[test]
    fn advance_happy_path_updates_timestamps() {
        let mut rec = make_record();
        let before = rec.updated_at.clone();
        // Tiny sleep so RFC3339 timestamp differs
        std::thread::sleep(std::time::Duration::from_millis(5));
        rec.advance(TransferStatus::Aggregating).unwrap();
        assert_eq!(rec.status, TransferStatus::Aggregating);
        assert!(rec.updated_at >= before);
        assert!(rec.completed_at.is_none());
    }

    #[test]
    fn advance_to_completed_sets_completed_at() {
        let mut rec = make_record();
        for next in [
            TransferStatus::Aggregating,
            TransferStatus::Staged,
            TransferStatus::Chunking,
            TransferStatus::Transferring,
            TransferStatus::Assembling,
            TransferStatus::Verifying,
            TransferStatus::Importing,
            TransferStatus::Completed,
        ] {
            rec.advance(next).unwrap();
        }
        assert!(rec.completed_at.is_some());
    }

    #[test]
    fn advance_invalid_transition_returns_error() {
        let mut rec = make_record();
        let err = rec.advance(TransferStatus::Verifying).unwrap_err();
        assert!(matches!(err, ShareError::InvalidTransition { .. }));
    }

    #[test]
    fn fail_sets_message_and_completed_at() {
        let mut rec = make_record();
        rec.advance(TransferStatus::Aggregating).unwrap();
        rec.advance(TransferStatus::Staged).unwrap();
        rec.fail("connection dropped");
        assert_eq!(rec.status, TransferStatus::Failed);
        assert_eq!(rec.error_message.as_deref(), Some("connection dropped"));
        assert!(rec.completed_at.is_some());
    }

    #[test]
    fn fail_on_terminal_is_noop() {
        let mut rec = make_record();
        // drive to Completed via full path
        for next in [
            TransferStatus::Aggregating,
            TransferStatus::Staged,
            TransferStatus::Chunking,
            TransferStatus::Transferring,
            TransferStatus::Assembling,
            TransferStatus::Verifying,
            TransferStatus::Importing,
            TransferStatus::Completed,
        ] {
            rec.advance(next).unwrap();
        }
        rec.fail("should not overwrite");
        assert_eq!(rec.status, TransferStatus::Completed);
        assert!(rec.error_message.is_none());
    }

    #[test]
    fn chunk_counters_saturate_not_overflow() {
        let mut rec = make_record();
        rec.set_archive_meta(1024, "abc123", 10);
        rec.add_chunks_generated(u32::MAX);
        rec.add_chunks_sent(5);
        rec.add_chunks_acknowledged(10);
        rec.add_chunks_verified(10);

        assert_eq!(rec.chunks_generated, u32::MAX);
        assert_eq!(rec.chunks_sent, 5);
        assert!(rec.all_chunks_acknowledged());
        assert!(rec.all_chunks_verified());
    }

    #[test]
    fn all_chunks_verified_false_before_total_set() {
        let rec = make_record();
        assert!(!rec.all_chunks_acknowledged());
        assert!(!rec.all_chunks_verified());
    }

    // ── TransferStore disk persistence ────────────────────────────────────

    #[test]
    fn create_save_load_roundtrip() {
        let dir = tempdir().unwrap();
        let store = TransferStore::new(dir.path());

        let rec = store
            .create("sess-abc", "orders", "src-01", "dst-02")
            .unwrap();

        assert!(store.exists());
        let loaded = store.load().unwrap();
        assert_eq!(loaded.transfer_id, rec.transfer_id);
        assert_eq!(loaded.session_id, "sess-abc");
        assert_eq!(loaded.collection_name, "orders");
        assert_eq!(loaded.status, TransferStatus::Created);
    }

    #[test]
    fn update_roundtrip_persists_state_change() {
        let dir = tempdir().unwrap();
        let store = TransferStore::new(dir.path());
        store.create("s1", "col", "src", "dst").unwrap();

        let updated = store
            .update(|r| r.advance(TransferStatus::Aggregating))
            .unwrap();
        assert_eq!(updated.status, TransferStatus::Aggregating);

        let reloaded = store.load().unwrap();
        assert_eq!(reloaded.status, TransferStatus::Aggregating);
    }

    #[test]
    fn update_propagates_inner_error_without_saving() {
        let dir = tempdir().unwrap();
        let store = TransferStore::new(dir.path());
        store.create("s2", "col", "src", "dst").unwrap();

        // Try an invalid transition — record should stay Created on disk
        let err = store
            .update(|r| r.advance(TransferStatus::Completed))
            .unwrap_err();
        assert!(matches!(err, ShareError::InvalidTransition { .. }));

        let reloaded = store.load().unwrap();
        assert_eq!(reloaded.status, TransferStatus::Created);
    }

    #[test]
    fn load_missing_file_returns_not_found() {
        let dir = tempdir().unwrap();
        let store = TransferStore::new(dir.path());
        let err = store.load().unwrap_err();
        assert!(matches!(err, ShareError::SessionNotFound(_)));
    }

    #[test]
    fn two_stores_in_different_dirs_are_fully_isolated() {
        let dir1 = tempdir().unwrap();
        let dir2 = tempdir().unwrap();
        let s1 = TransferStore::new(dir1.path());
        let s2 = TransferStore::new(dir2.path());

        s1.create("sess-a", "col_a", "src", "dst").unwrap();
        s2.create("sess-b", "col_b", "src", "dst").unwrap();

        s1.update(|r| r.advance(TransferStatus::Aggregating)).unwrap();

        // s2 must still be Created
        assert_eq!(s2.load().unwrap().status, TransferStatus::Created);
        assert_eq!(s1.load().unwrap().status, TransferStatus::Aggregating);
    }

    #[test]
    fn archive_meta_survives_disk_roundtrip() {
        let dir = tempdir().unwrap();
        let store = TransferStore::new(dir.path());
        store.create("s3", "col", "src", "dst").unwrap();

        store
            .update(|r| {
                r.set_archive_meta(99_000, "deadbeef", 7);
                Ok(())
            })
            .unwrap();

        let loaded = store.load().unwrap();
        assert_eq!(loaded.total_archive_size, Some(99_000));
        assert_eq!(loaded.archive_checksum.as_deref(), Some("deadbeef"));
        assert_eq!(loaded.total_chunk_count, Some(7));
    }

    #[test]
    fn fail_message_survives_disk_roundtrip() {
        let dir = tempdir().unwrap();
        let store = TransferStore::new(dir.path());
        store.create("s4", "col", "src", "dst").unwrap();

        store
            .update(|r| {
                r.fail("peer disconnected");
                Ok(())
            })
            .unwrap();

        let loaded = store.load().unwrap();
        assert_eq!(loaded.status, TransferStatus::Failed);
        assert_eq!(loaded.error_message.as_deref(), Some("peer disconnected"));
        assert!(loaded.completed_at.is_some());
    }
}
