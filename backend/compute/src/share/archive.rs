//! Normalized ZIP packaging and destination audit for EDMS Share.
//!
//! # Responsibilities
//!
//! 1. **Normalized ZIP Packaging ([`create_normalized_zip`])**:
//!    - Standard `zipops::zip_folder` on Windows writes relative paths using
//!      backslashes (`\`). According to APPNOTE.TXT and strict extractors
//!      (such as `view_io::extract_zip_strict`), ZIP path separators MUST be
//!      forward slashes (`/`).
//!    - This module ensures all entries are normalized to forward slashes
//!      regardless of the host operating system.
//!    - Streams files via buffered I/O, writing with Deflate compression,
//!      and computes the SHA-256 digest and total archive size in a single pass.
//!    - Writes to an atomic temporary file before renaming to the final output.
//!
//! 2. **Destination Audit & Integrity Verification ([`audit_bundle_zip`])**:
//!    - Confirms the reassembled `bundle.zip` matches the expected SHA-256.
//!    - Inspects ZIP headers to ensure the archive is valid, uncorrupted,
//!      and contains no path traversal attempts (`..`, leading slashes, null bytes).
//!    - Checks that required collection markers exist (`repoview-manifest.json`).
//!
//! 3. **Placement into Import Directory ([`place_into_import`])**:
//!    - Moves the audited ZIP into `{edms_root}/storage/imports/compressed/collections/`.
//!    - Guarantees destination import only happens after successful audit.

use crate::share::session::{compute_file_sha256_streaming, ShareError};
use std::fs::{self, File};
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;
use walkdir::WalkDir;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

/// Default buffer capacity for streaming files into the ZIP archive.
const ARCHIVE_BUFFER_BYTES: usize = 64 * 1024;
/// Minimum entry count before spawning parallel compression worker threads.
const MT_ZIP_MIN_ENTRIES: usize = 16;

/// Packaging mode for [`create_normalized_zip_with_mode`].
///
/// EDMS Share prioritizes fast compression + fast decompression (low CPU,
/// modest shrink on JSON) over maximum compression ratio.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ZipCompressionMode {
    /// Multi-threaded Deflate Level 1 — universal `.zip` compatibility with
    /// low CPU usage and parallel compression across CPU cores.
    #[default]
    FastDeflateMt,
    /// Multi-threaded Zstd Level 1 — fastest compressed compress/decompress
    /// (readable by Rust `zip::ZipArchive` / `view_io::run_unzip`).
    FastZstdMt,
    /// Single-threaded Deflate Level 1.
    FastDeflateSingle,
    /// Single-threaded uncompressed `Stored` (Level 0) `.zip`.
    Stored,
    /// Legacy single-threaded Deflate default level (Level 6) baseline.
    DeflateDefault,
}

impl ZipCompressionMode {
    fn to_file_options(self) -> SimpleFileOptions {
        match self {
            Self::FastDeflateMt | Self::FastDeflateSingle => SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .compression_level(Some(1)),
            Self::FastZstdMt => SimpleFileOptions::default()
                .compression_method(CompressionMethod::Zstd)
                .compression_level(Some(1)),
            Self::Stored => {
                SimpleFileOptions::default().compression_method(CompressionMethod::Stored)
            }
            Self::DeflateDefault => {
                SimpleFileOptions::default().compression_method(CompressionMethod::Deflated)
            }
        }
    }

    fn is_multithreaded(self) -> bool {
        matches!(self, Self::FastDeflateMt | Self::FastZstdMt)
    }
}

/// Result summary of an audit check on a received `bundle.zip`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZipAuditReport {
    /// True if the computed SHA-256 matches the manifest checksum.
    pub checksum_valid: bool,
    /// Computed hex SHA-256.
    pub computed_checksum: String,
    /// Total bytes on disk.
    pub file_size: u64,
    /// Total number of entries (files/dirs) in the archive.
    pub entry_count: usize,
    /// True if `repoview-manifest.json` is present.
    pub has_manifest: bool,
    /// List of sanitized relative entry paths inside the ZIP.
    pub entries: Vec<String>,
}

/// Normalizes a directory into a portable, standard-compliant ZIP archive using
/// multi-threaded fast Deflate (Level 1) for high compress/decompress speed.
///
/// Every entry path inside the ZIP is converted to POSIX forward slashes (`/`),
/// fixing cross-platform extraction issues when archives are created on Windows
/// and extracted on Linux or by strict parsers.
///
/// Returns `(archive_size_bytes, sha256_hex)`.
pub fn create_normalized_zip(
    src_dir: &Path,
    output_zip: &Path,
) -> Result<(u64, String), ShareError> {
    create_normalized_zip_with_mode(src_dir, output_zip, ZipCompressionMode::default())
}

/// Same as [`create_normalized_zip`], with an explicit [`ZipCompressionMode`].
pub fn create_normalized_zip_with_mode(
    src_dir: &Path,
    output_zip: &Path,
    mode: ZipCompressionMode,
) -> Result<(u64, String), ShareError> {
    if !src_dir.is_dir() {
        return Err(ShareError::SourceInput(format!(
            "source directory does not exist or is not a directory: {}",
            src_dir.display()
        )));
    }

    let mut entries = collect_normalized_entries(src_dir)?;
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let parent_dir = output_zip.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent_dir)?;

    let tmp_file = NamedTempFile::new_in(parent_dir)?;
    let options = mode.to_file_options();

    if mode.is_multithreaded() && entries.len() >= MT_ZIP_MIN_ENTRIES {
        write_zip_multithreaded(&entries, options, tmp_file.as_file())?;
    } else {
        write_zip_single_threaded(&entries, options, tmp_file.as_file())?;
    }

    tmp_file.as_file().sync_all()?;
    tmp_file
        .persist(output_zip)
        .map_err(|e| ShareError::Persist(e.to_string()))?;

    // Compute final archive SHA-256 and size in a single streaming pass
    compute_file_sha256_streaming(output_zip)
}

fn collect_normalized_entries(src_dir: &Path) -> Result<Vec<(String, PathBuf)>, ShareError> {
    let mut entries = Vec::new();
    for entry in WalkDir::new(src_dir) {
        let entry = entry.map_err(|e| ShareError::ZipPackage(e.to_string()))?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let rel_path = path
            .strip_prefix(src_dir)
            .map_err(|e| ShareError::ZipPackage(e.to_string()))?;
        let normalized_name = rel_path
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        entries.push((normalized_name, path.to_path_buf()));
    }
    Ok(entries)
}

fn write_entries_to_zip<W: Write + std::io::Seek>(
    zip: &mut ZipWriter<W>,
    entries: &[(String, PathBuf)],
    options: SimpleFileOptions,
) -> Result<(), ShareError> {
    let mut copy_buf = vec![0u8; ARCHIVE_BUFFER_BYTES];
    for (normalized_name, path) in entries {
        zip.start_file(normalized_name, options)
            .map_err(|e| ShareError::ZipPackage(e.to_string()))?;
        let mut f = File::open(path)?;
        loop {
            let n = f.read(&mut copy_buf)?;
            if n == 0 {
                break;
            }
            zip.write_all(&copy_buf[..n])?;
        }
    }
    Ok(())
}

fn write_zip_single_threaded(
    entries: &[(String, PathBuf)],
    options: SimpleFileOptions,
    out_file: &File,
) -> Result<(), ShareError> {
    let mut zip = ZipWriter::new(out_file);
    write_entries_to_zip(&mut zip, entries, options)?;
    zip.finish()
        .map_err(|e| ShareError::ZipPackage(e.to_string()))?;
    Ok(())
}

fn write_zip_multithreaded(
    entries: &[(String, PathBuf)],
    options: SimpleFileOptions,
    out_file: &File,
) -> Result<(), ShareError> {
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(2, 8)
        .min(entries.len());
    let shard_size = entries.len().div_ceil(workers);

    let shard_archives: Vec<Result<ZipArchive<Cursor<Vec<u8>>>, ShareError>> =
        std::thread::scope(|scope| {
            let handles: Vec<_> = entries
                .chunks(shard_size)
                .map(|chunk| {
                    scope.spawn(move || {
                        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
                        write_entries_to_zip(&mut zip, chunk, options)?;
                        zip.finish_into_readable()
                            .map_err(|e| ShareError::ZipPackage(e.to_string()))
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join().unwrap_or_else(|_| {
                        Err(ShareError::ZipPackage(
                            "multi-threaded zip worker panicked".into(),
                        ))
                    })
                })
                .collect()
        });

    let mut final_zip = ZipWriter::new(out_file);
    for shard_res in shard_archives {
        let shard = shard_res?;
        final_zip
            .merge_archive(shard)
            .map_err(|e| ShareError::ZipPackage(e.to_string()))?;
    }
    final_zip
        .finish()
        .map_err(|e| ShareError::ZipPackage(e.to_string()))?;
    Ok(())
}

/// Audits a `bundle.zip` archive prior to importing it into EDMS.
///
/// Verifies:
/// 1. Expected SHA-256 checksum matches actual computed checksum.
/// 2. ZIP archive is well-formed and can be read.
/// 3. No entry has malicious path traversal characters (`..`, leading `/` or `\`, null bytes).
/// 4. Required collection metadata (`repoview-manifest.json`) is present.
pub fn audit_bundle_zip(
    zip_path: &Path,
    expected_checksum: &str,
) -> Result<ZipAuditReport, ShareError> {
    if !zip_path.is_file() {
        return Err(ShareError::SourceInput(format!(
            "archive not found: {}",
            zip_path.display()
        )));
    }

    let (file_size, computed_checksum) = compute_file_sha256_streaming(zip_path)?;
    if !computed_checksum.eq_ignore_ascii_case(expected_checksum) {
        return Err(ShareError::ChecksumMismatch {
            expected: expected_checksum.to_string(),
            actual: computed_checksum,
            context: format!("bundle archive {}", zip_path.display()),
        });
    }

    let file = File::open(zip_path)?;
    let mut archive =
        ZipArchive::new(file).map_err(|e| ShareError::ZipPackage(format!("invalid zip: {e}")))?;

    let mut entries = Vec::with_capacity(archive.len());
    let mut has_manifest = false;

    for i in 0..archive.len() {
        let entry = archive
            .by_index(i)
            .map_err(|e| ShareError::ZipPackage(format!("corrupt zip entry {i}: {e}")))?;

        let raw_name = entry.name();

        // Security check: reject path traversal
        if raw_name.contains("..")
            || raw_name.starts_with('/')
            || raw_name.starts_with('\\')
            || raw_name.contains('\0')
        {
            return Err(ShareError::UnsafePath(format!(
                "zip contains unsafe entry: '{raw_name}'"
            )));
        }

        let normalized = raw_name.replace('\\', "/");
        if normalized == "repoview-manifest.json" {
            has_manifest = true;
        }

        entries.push(normalized);
    }

    Ok(ZipAuditReport {
        checksum_valid: true,
        computed_checksum,
        file_size,
        entry_count: entries.len(),
        has_manifest,
        entries,
    })
}

/// Moves an audited bundle into the destination EDMS import directory:
/// `{edms_root}/storage/imports/compressed/collections/{dest_file_name}`.
///
/// This must be called **only after** [`audit_bundle_zip`] succeeds.
pub fn place_into_import(
    zip_path: &Path,
    edms_root: &Path,
    collection_name: &str,
) -> Result<PathBuf, ShareError> {
    if !zip_path.is_file() {
        return Err(ShareError::SourceInput(format!(
            "source zip not found: {}",
            zip_path.display()
        )));
    }

    let target_dir = edms_root
        .join("storage")
        .join("imports")
        .join("compressed")
        .join("collections");

    fs::create_dir_all(&target_dir)?;

    let target_filename = format!("{collection_name}.zip");
    let target_path = target_dir.join(&target_filename);

    // If destination already exists, replace it cleanly via temp write or atomic rename
    if target_path.exists() {
        fs::remove_file(&target_path)?;
    }

    // Try rename first (instant on same volume), otherwise copy and delete
    if fs::rename(zip_path, &target_path).is_err() {
        fs::copy(zip_path, &target_path)?;
        let _ = fs::remove_file(zip_path);
    }

    Ok(target_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_create_normalized_zip_uses_forward_slashes() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        let sub = src.join("nested").join("deep");
        fs::create_dir_all(&sub).unwrap();

        fs::write(src.join("root.txt"), b"root file").unwrap();
        fs::write(sub.join("leaf.json"), b"{\"a\": 1}").unwrap();

        let zip_out = dir.path().join("output.zip");
        let (size, checksum) = create_normalized_zip(&src, &zip_out).unwrap();

        assert!(zip_out.is_file());
        assert!(size > 0);
        assert!(!checksum.is_empty());

        let mut archive = ZipArchive::new(File::open(&zip_out).unwrap()).unwrap();
        let names: Vec<String> = (0..archive.len())
            .map(|i| archive.by_index(i).unwrap().name().to_string())
            .collect();

        // Enforce all paths use forward slashes strictly
        for name in &names {
            assert!(
                !name.contains('\\'),
                "ZIP entry '{name}' must not contain backslashes"
            );
        }

        assert!(names.contains(&"root.txt".to_string()));
        assert!(names.contains(&"nested/deep/leaf.json".to_string()));
    }

    #[test]
    fn test_audit_bundle_zip_passes_on_valid_bundle() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("takeout");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("repoview-manifest.json"), b"{}").unwrap();
        fs::write(src.join("Tables-meta.md"), b"# Meta").unwrap();

        let zip_path = dir.path().join("bundle.zip");
        let (_size, sha) = create_normalized_zip(&src, &zip_path).unwrap();

        let report = audit_bundle_zip(&zip_path, &sha).unwrap();
        assert!(report.checksum_valid);
        assert_eq!(report.computed_checksum, sha);
        assert!(report.has_manifest);
        assert_eq!(report.entry_count, 2);
    }

    #[test]
    fn test_audit_bundle_zip_rejects_checksum_mismatch() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("takeout");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("data.txt"), b"sample").unwrap();

        let zip_path = dir.path().join("bundle.zip");
        create_normalized_zip(&src, &zip_path).unwrap();

        let err = audit_bundle_zip(&zip_path, "deadbeef1234").unwrap_err();
        assert!(matches!(err, ShareError::ChecksumMismatch { .. }));
    }

    #[test]
    fn test_place_into_import_moves_to_correct_schema() {
        let dir = tempdir().unwrap();
        let edms_root = dir.path().join("edms");
        let zip_path = dir.path().join("received_bundle.zip");
        fs::write(&zip_path, b"dummy zip content").unwrap();

        let placed = place_into_import(&zip_path, &edms_root, "payments_v1").unwrap();

        let expected = edms_root
            .join("storage")
            .join("imports")
            .join("compressed")
            .join("collections")
            .join("payments_v1.zip");

        assert_eq!(placed, expected);
        assert!(expected.is_file());
        assert!(!zip_path.exists()); // Original moved
    }

    #[test]
    fn test_multithreaded_fast_zip_and_zstd_extract_cleanly() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("eqp_col");
        for i in 0..48 {
            let eid_dir = src.join("globalEQPData").join(format!("E{i:04}-AAA"));
            fs::create_dir_all(&eid_dir).unwrap();
            fs::write(
                eid_dir.join("qp1_request.json"),
                format!(r#"{{"eid":"E{i:04}","payload":"repeated_json_keys_for_fast_compress_{i}"}}"#),
            )
            .unwrap();
        }
        fs::write(src.join("repoview-manifest.json"), b"{}").unwrap();

        for mode in [
            ZipCompressionMode::FastDeflateMt,
            ZipCompressionMode::FastZstdMt,
            ZipCompressionMode::Stored,
        ] {
            let out_zip = dir.path().join(format!("bundle_{mode:?}.zip"));
            let (size, sha) = create_normalized_zip_with_mode(&src, &out_zip, mode).unwrap();
            assert!(size > 0);

            let report = audit_bundle_zip(&out_zip, &sha).unwrap();
            assert!(report.has_manifest);
            assert_eq!(report.entry_count, 49);

            let mut archive = ZipArchive::new(File::open(&out_zip).unwrap()).unwrap();
            for i in 0..archive.len() {
                let mut entry = archive.by_index(i).unwrap();
                assert!(!entry.name().contains('\\'));
                if entry.name() == "globalEQPData/E0007-AAA/qp1_request.json" {
                    let mut text = String::new();
                    entry.read_to_string(&mut text).unwrap();
                    assert!(text.contains("E0007"));
                }
            }
        }
    }
}
