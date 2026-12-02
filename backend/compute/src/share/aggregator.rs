//! Aggregation: gather selected collection/endpoint EQP data into the
//! session staging directory before it is archived into `bundle.zip`.
//!
//! # What aggregation produces
//!
//! The staging directory mirrors the collection takeout layout that
//! `view_io::run_takeout` and the existing importer already understand:
//!
//! ```text
//! {session_dir}/staged/
//! ├── repoview-manifest.json   ← written by this module
//! ├── Tables-meta.md           ← written by this module
//! └── globalEQPData/
//!     └── {EID}/
//!         ├── {EID}-request-N.json
//!         ├── {EID}-response-N.json
//!         └── {EID}-headers-N.json
//! ```
//!
//! This layout is what `zipops::zip_folder` will then package, and what
//! `view_io::import_collection_takeout` on the receiver side will unpack.
//!
//! # What this module does NOT do
//!
//! - It does **not** read the SQLite database.  EID lists must be provided
//!   by the caller (the webserver or IPC handler) which has database access.
//! - It does **not** create `bundle.zip`.  That is done by
//!   [`crate::share::session::ShareSessionManager::stage_source`].
//! - It does **not** modify or delete anything from live EDMS storage.
//!
//! # Windows path separator note
//!
//! `view_io::copy_eqp_dir` copies flat files only (no sub-dirs) so there is
//! no path separator issue on Windows for EQP data.  The separator bug in
//! `zipops::zip_folder` is a concern for the archive step, not here.

use crate::share::session::ShareError;
use crate::view_io::copy_eqp_dir;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

// ── Public constants ──────────────────────────────────────────────────────

/// Sub-directory inside the session directory used for aggregated data.
pub const STAGED_DATA_DIR: &str = "staged";

/// Name of the manifest file written inside the staged directory.
pub const MANIFEST_FILE: &str = "repoview-manifest.json";

/// Name of the human-readable metadata file written inside staged directory.
pub const META_FILE: &str = "Tables-meta.md";

/// Sub-directory inside staged that holds per-EID EQP data.
pub const EQP_DATA_DIR: &str = "globalEQPData";

// ── Input types ───────────────────────────────────────────────────────────

/// One endpoint entry the aggregator will copy EQP data for.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EndpointEntry {
    /// The endpoint's canonical EID (e.g. `E0001-AAA`).
    pub eid: String,
    /// Optional human-readable URL, included in the manifest for reference.
    pub endpoint_url: Option<String>,
}

/// Everything the aggregator needs to build the staged directory.
///
/// The caller (webserver / IPC handler) is responsible for resolving
/// `eqp_root` and `endpoints` from the EDMS database before invoking this.
#[derive(Debug, Clone)]
pub struct AggregateConfig {
    /// Session directory (already created by [`ShareSessionManager`]).
    pub session_dir: PathBuf,

    /// Collection name being shared (written into manifest).
    pub collection_name: String,

    /// `{edms_root}/storage/globalEQPData` — the live EQP data directory.
    pub eqp_root: PathBuf,

    /// Endpoints whose EQP data should be included.
    pub endpoints: Vec<EndpointEntry>,

    /// Any extra metadata to embed in `repoview-manifest.json` under the
    /// `"share"` key.  Pass `None` to omit it.
    pub extra_manifest_meta: Option<Value>,
}

// ── Output ────────────────────────────────────────────────────────────────

/// Summary of what the aggregator produced.
#[derive(Debug, Clone)]
pub struct AggregateResult {
    /// Absolute path to the staged directory (`{session_dir}/staged/`).
    pub staged_dir: PathBuf,
    /// Absolute path to `repoview-manifest.json`.
    pub manifest_path: PathBuf,
    /// Number of EIDs for which at least one file was copied.
    pub eids_copied: usize,
    /// Number of individual EQP files copied across all EIDs.
    pub files_copied: usize,
    /// EIDs that exist in `endpoints` but had no EQP folder on disk.
    /// This is not an error — an endpoint might have been registered but
    /// never had a QP stored.  The caller decides whether to treat this as
    /// a warning.
    pub missing_eids: Vec<String>,
}

// ── Core function ─────────────────────────────────────────────────────────

/// Aggregates selected endpoint EQP data from live EDMS storage into the
/// session staging directory, then writes `repoview-manifest.json` and
/// `Tables-meta.md`.
///
/// Safe to call from `edms-child` — pure filesystem operations, no DB.
///
/// Returns [`AggregateResult`] on success. The staged directory is created
/// by this function; calling it twice on the same session directory will
/// return [`ShareError::Io`] because the staged dir already exists.
pub fn aggregate_collection(config: AggregateConfig) -> Result<AggregateResult, ShareError> {
    validate_eqp_root(&config.eqp_root)?;

    let staged_dir = config.session_dir.join(STAGED_DATA_DIR);
    let eqp_out_root = staged_dir.join(EQP_DATA_DIR);

    // Create staged/ and staged/globalEQPData/ — fail if already present so
    // we never silently merge two aggregations into the same session.
    fs::create_dir(&staged_dir).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            ShareError::SessionAlreadyExists(format!(
                "staged directory already exists: {}",
                staged_dir.display()
            ))
        } else {
            ShareError::Io(e)
        }
    })?;

    match run_aggregate_into_staged(&config, &staged_dir, &eqp_out_root) {
        Ok(res) => Ok(res),
        Err(e) => {
            // Roll back partial staged directory so retries do not hit SessionAlreadyExists.
            let _ = fs::remove_dir_all(&staged_dir);
            Err(e)
        }
    }
}

fn run_aggregate_into_staged(
    config: &AggregateConfig,
    staged_dir: &Path,
    eqp_out_root: &Path,
) -> Result<AggregateResult, ShareError> {
    fs::create_dir_all(eqp_out_root)?;

    // Deduplicate endpoints while preserving caller order so repeated EIDs
    // are not copied or counted multiple times.
    let mut seen_eids = HashSet::with_capacity(config.endpoints.len());
    let mut eids_copied = 0usize;
    let mut files_copied = 0usize;
    let mut missing_eids: Vec<String> = Vec::new();

    for entry in &config.endpoints {
        validate_eid(&entry.eid).map_err(|_| {
            ShareError::SourceInput(format!("invalid EID in endpoint list: '{}'", entry.eid))
        })?;

        if !seen_eids.insert(entry.eid.clone()) {
            continue;
        }

        let src = config.eqp_root.join(&entry.eid);
        if !src.is_dir() {
            missing_eids.push(entry.eid.clone());
            continue;
        }

        let dst = eqp_out_root.join(&entry.eid);
        // copy_eqp_dir copies flat files only, same EID name (no rename).
        let n = copy_eqp_dir(&src, &dst, &entry.eid, &entry.eid)
            .map_err(ShareError::Io)?;
        files_copied += n;
        if n > 0 {
            eids_copied += 1;
        }
    }

    // Write repoview-manifest.json.
    let manifest_path = staged_dir.join(MANIFEST_FILE);
    write_manifest(&manifest_path, config)?;

    // Write Tables-meta.md.
    let meta_path = staged_dir.join(META_FILE);
    write_meta(&meta_path, config, eids_copied, files_copied)?;

    Ok(AggregateResult {
        staged_dir: staged_dir.to_path_buf(),
        manifest_path,
        eids_copied,
        files_copied,
        missing_eids,
    })
}

// ── Helpers ───────────────────────────────────────────────────────────────

/// Writes `repoview-manifest.json` using the same serde_json conventions as
/// the rest of the codebase (pretty-printed, trailing newline).
fn write_manifest(path: &Path, config: &AggregateConfig) -> Result<(), ShareError> {
    let now = Utc::now().to_rfc3339();
    let endpoint_eids: Vec<&str> = config.endpoints.iter().map(|e| e.eid.as_str()).collect();

    let mut manifest = json!({
        "repoview": {
            "kind": "collection",
            "name": config.collection_name,
            "exported_at": now,
            "exported_by": "hashedtokens-edms-share",
            "endpoint_count": config.endpoints.len(),
            "eids": endpoint_eids,
        }
    });

    // Merge in any caller-supplied extra metadata.
    if let Some(extra) = &config.extra_manifest_meta {
        if let (Some(root_obj), Some(extra_obj)) =
            (manifest.as_object_mut(), extra.as_object())
        {
            root_obj.insert("share".to_string(), json!(extra_obj));
        }
    }

    let file = fs::File::create(path)?;
    let mut writer = std::io::BufWriter::new(file);
    serde_json::to_writer_pretty(&mut writer, &manifest)?;
    use std::io::Write;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}

/// Writes a human-readable `Tables-meta.md` summary file.
fn write_meta(
    path: &Path,
    config: &AggregateConfig,
    eids_copied: usize,
    files_copied: usize,
) -> Result<(), ShareError> {
    let now = Utc::now().to_rfc3339();
    let content = format!(
        "# Tables-meta\n\n\
         ## Share Takeout\n\n\
         - Collection: `{}`\n\
         - Endpoints included: {}\n\
         - EIDs with data: {}\n\
         - EQP files copied: {}\n\
         - Exported at: {}\n\
         - Exported by: hashedtokens-edms-share\n",
        config.collection_name,
        config.endpoints.len(),
        eids_copied,
        files_copied,
        now,
    );
    fs::write(path, content.as_bytes())?;
    Ok(())
}

/// Validates that the EQP root directory exists and is a directory.
fn validate_eqp_root(eqp_root: &Path) -> Result<(), ShareError> {
    if !eqp_root.exists() {
        return Err(ShareError::SourceInput(format!(
            "eqp_root does not exist: {}",
            eqp_root.display()
        )));
    }
    if !eqp_root.is_dir() {
        return Err(ShareError::SourceInput(format!(
            "eqp_root is not a directory: {}",
            eqp_root.display()
        )));
    }
    Ok(())
}

/// Basic EID validation: non-empty, ASCII alphanumeric + `-`, max 64 chars.
/// Prevents directory traversal in `eqp_root.join(eid)`.
fn validate_eid(eid: &str) -> Result<(), ()> {
    if eid.is_empty() || eid.len() > 64 {
        return Err(());
    }
    if eid == "." || eid == ".." {
        return Err(());
    }
    if !eid
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(());
    }
    Ok(())
}

// ── Tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::fs;
    use tempfile::tempdir;

    // ── helpers ───────────────────────────────────────────────────────────

    fn make_eqp(root: &Path, eid: &str, count: usize) {
        let dir = root.join(eid);
        fs::create_dir_all(&dir).unwrap();
        for i in 1..=count {
            fs::write(dir.join(format!("{eid}-request-{i}.json")), b"{}").unwrap();
            fs::write(dir.join(format!("{eid}-response-{i}.json")), b"{}").unwrap();
            fs::write(dir.join(format!("{eid}-headers-{i}.json")), b"{}").unwrap();
        }
    }

    fn entry(eid: &str) -> EndpointEntry {
        EndpointEntry {
            eid: eid.to_string(),
            endpoint_url: Some(format!("https://api.example.test/{eid}")),
        }
    }

    fn make_config(session_dir: &Path, eqp_root: &Path, eids: &[&str]) -> AggregateConfig {
        AggregateConfig {
            session_dir: session_dir.to_path_buf(),
            collection_name: "test_collection".to_string(),
            eqp_root: eqp_root.to_path_buf(),
            endpoints: eids.iter().map(|e| entry(e)).collect(),
            extra_manifest_meta: None,
        }
    }

    // ── basic aggregation ─────────────────────────────────────────────────

    #[test]
    fn happy_path_copies_all_eqp_files_and_writes_manifest() {
        let dir = tempdir().unwrap();
        let eqp_root = dir.path().join("globalEQPData");
        fs::create_dir_all(&eqp_root).unwrap();
        let session_dir = dir.path().join("session");
        fs::create_dir_all(&session_dir).unwrap();

        make_eqp(&eqp_root, "E0001-AAA", 2); // 6 files
        make_eqp(&eqp_root, "E0002-BBB", 1); // 3 files

        let result = aggregate_collection(make_config(
            &session_dir,
            &eqp_root,
            &["E0001-AAA", "E0002-BBB"],
        ))
        .unwrap();

        assert_eq!(result.eids_copied, 2);
        assert_eq!(result.files_copied, 9);
        assert!(result.missing_eids.is_empty());

        // staged/ structure
        let staged = session_dir.join("staged");
        assert!(staged.is_dir());
        assert!(staged.join("repoview-manifest.json").is_file());
        assert!(staged.join("Tables-meta.md").is_file());
        assert!(staged.join("globalEQPData/E0001-AAA/E0001-AAA-request-1.json").is_file());
        assert!(staged.join("globalEQPData/E0001-AAA/E0001-AAA-request-2.json").is_file());
        assert!(staged.join("globalEQPData/E0002-BBB/E0002-BBB-request-1.json").is_file());
    }

    #[test]
    fn manifest_contains_expected_fields() {
        let dir = tempdir().unwrap();
        let eqp_root = dir.path().join("eqp");
        fs::create_dir_all(&eqp_root).unwrap();
        let session_dir = dir.path().join("sess");
        fs::create_dir_all(&session_dir).unwrap();

        make_eqp(&eqp_root, "E0001-AAA", 1);

        let result =
            aggregate_collection(make_config(&session_dir, &eqp_root, &["E0001-AAA"])).unwrap();

        let raw = fs::read_to_string(&result.manifest_path).unwrap();
        let val: Value = serde_json::from_str(&raw).unwrap();

        assert_eq!(val["repoview"]["kind"], "collection");
        assert_eq!(val["repoview"]["name"], "test_collection");
        assert_eq!(val["repoview"]["endpoint_count"], 1);
        let eids = val["repoview"]["eids"].as_array().unwrap();
        assert_eq!(eids.len(), 1);
        assert_eq!(eids[0], "E0001-AAA");
    }

    #[test]
    fn extra_manifest_meta_appears_under_share_key() {
        let dir = tempdir().unwrap();
        let eqp_root = dir.path().join("eqp");
        fs::create_dir_all(&eqp_root).unwrap();
        let session_dir = dir.path().join("sess");
        fs::create_dir_all(&session_dir).unwrap();
        make_eqp(&eqp_root, "E0001-AAA", 1);

        let mut cfg = make_config(&session_dir, &eqp_root, &["E0001-AAA"]);
        cfg.extra_manifest_meta =
            Some(json!({"transfer_id": "txn-999", "source_edms": "src-01"}));

        let result = aggregate_collection(cfg).unwrap();
        let val: Value =
            serde_json::from_str(&fs::read_to_string(&result.manifest_path).unwrap()).unwrap();

        assert_eq!(val["share"]["transfer_id"], "txn-999");
        assert_eq!(val["share"]["source_edms"], "src-01");
    }

    #[test]
    fn missing_eqp_folder_is_reported_not_error() {
        let dir = tempdir().unwrap();
        let eqp_root = dir.path().join("eqp");
        fs::create_dir_all(&eqp_root).unwrap();
        let session_dir = dir.path().join("sess");
        fs::create_dir_all(&session_dir).unwrap();

        // E0001-AAA has data; E0002-BBB does not exist on disk
        make_eqp(&eqp_root, "E0001-AAA", 1);

        let result = aggregate_collection(make_config(
            &session_dir,
            &eqp_root,
            &["E0001-AAA", "E0002-BBB"],
        ))
        .unwrap();

        assert_eq!(result.eids_copied, 1);
        assert_eq!(result.missing_eids, vec!["E0002-BBB"]);
    }

    #[test]
    fn all_eids_missing_is_still_ok_staged_dir_exists() {
        let dir = tempdir().unwrap();
        let eqp_root = dir.path().join("eqp");
        fs::create_dir_all(&eqp_root).unwrap();
        let session_dir = dir.path().join("sess");
        fs::create_dir_all(&session_dir).unwrap();

        let result =
            aggregate_collection(make_config(&session_dir, &eqp_root, &["E0001-AAA"])).unwrap();

        assert_eq!(result.eids_copied, 0);
        assert_eq!(result.files_copied, 0);
        assert_eq!(result.missing_eids, vec!["E0001-AAA"]);
        // staged/ and manifest still written
        assert!(result.staged_dir.is_dir());
        assert!(result.manifest_path.is_file());
    }

    #[test]
    fn zero_endpoints_produces_empty_staged_dir_with_manifest() {
        let dir = tempdir().unwrap();
        let eqp_root = dir.path().join("eqp");
        fs::create_dir_all(&eqp_root).unwrap();
        let session_dir = dir.path().join("sess");
        fs::create_dir_all(&session_dir).unwrap();

        let result = aggregate_collection(make_config(&session_dir, &eqp_root, &[])).unwrap();

        assert_eq!(result.eids_copied, 0);
        assert_eq!(result.files_copied, 0);
        assert!(result.missing_eids.is_empty());
        assert!(result.manifest_path.is_file());
    }

    // ── error cases ───────────────────────────────────────────────────────

    #[test]
    fn missing_eqp_root_returns_source_input_error() {
        let dir = tempdir().unwrap();
        let session_dir = dir.path().join("sess");
        fs::create_dir_all(&session_dir).unwrap();

        let err = aggregate_collection(make_config(
            &session_dir,
            &dir.path().join("does_not_exist"),
            &[],
        ))
        .unwrap_err();
        assert!(matches!(err, ShareError::SourceInput(_)));
    }

    #[test]
    fn calling_aggregate_twice_on_same_session_returns_error() {
        let dir = tempdir().unwrap();
        let eqp_root = dir.path().join("eqp");
        fs::create_dir_all(&eqp_root).unwrap();
        let session_dir = dir.path().join("sess");
        fs::create_dir_all(&session_dir).unwrap();

        let cfg = make_config(&session_dir, &eqp_root, &[]);
        aggregate_collection(cfg.clone()).unwrap();
        let err = aggregate_collection(cfg).unwrap_err();
        assert!(matches!(err, ShareError::SessionAlreadyExists(_)));
    }

    #[test]
    fn invalid_eid_traversal_attempt_blocked() {
        let dir = tempdir().unwrap();
        let eqp_root = dir.path().join("eqp");
        fs::create_dir_all(&eqp_root).unwrap();

        for (i, bad_eid) in ["../escape", ".", "..", "bad/eid", "bad\\eid", ""].iter().enumerate() {
            let mut cfg = make_config(&dir.path().join("dummy"), &eqp_root, &[]);
            // Give each attempt a unique session dir so staged/ never pre-exists
            let s = dir.path().join(format!("sess_bad_{i}"));
            fs::create_dir_all(&s).unwrap();
            cfg.session_dir = s;
            cfg.endpoints = vec![EndpointEntry {
                eid: bad_eid.to_string(),
                endpoint_url: None,
            }];
            let err = aggregate_collection(cfg).unwrap_err();
            assert!(
                matches!(err, ShareError::SourceInput(_)),
                "expected SourceInput for eid='{bad_eid}', got {err:?}"
            );
        }
    }

    // ── isolation ─────────────────────────────────────────────────────────

    #[test]
    fn two_concurrent_sessions_do_not_share_staged_dirs() {
        let dir = tempdir().unwrap();
        let eqp_root = dir.path().join("eqp");
        fs::create_dir_all(&eqp_root).unwrap();
        make_eqp(&eqp_root, "E0001-AAA", 1);
        make_eqp(&eqp_root, "E0002-BBB", 1);

        let sess_a = dir.path().join("sess_a");
        let sess_b = dir.path().join("sess_b");
        fs::create_dir_all(&sess_a).unwrap();
        fs::create_dir_all(&sess_b).unwrap();

        let r_a =
            aggregate_collection(make_config(&sess_a, &eqp_root, &["E0001-AAA"])).unwrap();
        let r_b =
            aggregate_collection(make_config(&sess_b, &eqp_root, &["E0002-BBB"])).unwrap();

        // A only has E0001-AAA
        assert!(r_a.staged_dir.join("globalEQPData/E0001-AAA").is_dir());
        assert!(!r_a.staged_dir.join("globalEQPData/E0002-BBB").exists());

        // B only has E0002-BBB
        assert!(r_b.staged_dir.join("globalEQPData/E0002-BBB").is_dir());
        assert!(!r_b.staged_dir.join("globalEQPData/E0001-AAA").exists());
    }

    // ── tables-meta ───────────────────────────────────────────────────────

    #[test]
    fn tables_meta_contains_collection_and_counts() {
        let dir = tempdir().unwrap();
        let eqp_root = dir.path().join("eqp");
        fs::create_dir_all(&eqp_root).unwrap();
        let session_dir = dir.path().join("sess");
        fs::create_dir_all(&session_dir).unwrap();
        make_eqp(&eqp_root, "E0001-AAA", 2);

        aggregate_collection(make_config(&session_dir, &eqp_root, &["E0001-AAA"])).unwrap();

        let meta = fs::read_to_string(session_dir.join("staged/Tables-meta.md")).unwrap();
        assert!(meta.contains("test_collection"));
        assert!(meta.contains("Endpoints included: 1"));
        assert!(meta.contains("EIDs with data: 1"));
        assert!(meta.contains("EQP files copied: 6")); // 2 QPs × 3 files each
    }

    #[test]
    fn duplicate_eids_are_deduplicated_and_failed_run_rolls_back_staged() {
        let dir = tempdir().unwrap();
        let eqp_root = dir.path().join("eqp");
        fs::create_dir_all(&eqp_root).unwrap();
        make_eqp(&eqp_root, "E0001-AAA", 1);

        // 1. Duplicate EIDs should only copy & count once.
        let sess_dup = dir.path().join("sess_dup");
        fs::create_dir_all(&sess_dup).unwrap();
        let res = aggregate_collection(make_config(
            &sess_dup,
            &eqp_root,
            &["E0001-AAA", "E0001-AAA"],
        ))
        .unwrap();
        assert_eq!(res.eids_copied, 1);
        assert_eq!(res.files_copied, 3);

        // 2. Invalid EID partway through must roll back staged/ so a retry can succeed.
        let sess_fail = dir.path().join("sess_fail");
        fs::create_dir_all(&sess_fail).unwrap();
        let err = aggregate_collection(make_config(
            &sess_fail,
            &eqp_root,
            &["E0001-AAA", "../bad"],
        ))
        .unwrap_err();
        assert!(matches!(err, ShareError::SourceInput(_)));
        assert!(!sess_fail.join("staged").exists());
    }
}
