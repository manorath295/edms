# EDMS Share Infrastructure — Flow & Integration Guide

This folder (`backend/compute/src/share/`) contains the disk, ZIP packaging, chunking, verification, and IPC building blocks for **EDMS Collection Sharing**.

---

## 1. End-to-End Flow

```text
[ Sender EDMS ]                                                        [ Receiver EDMS ]
1. share_aggregate  ─► copies EIDs + manifest/Tables-meta
2. archive.rs       ─► multi-threaded Deflate L1 -> bundle.zip
3. session.rs       ─► 1 SHA-256 hash + ShareManifest (32 KiB chunks)
4. ChunkReader      ═══( WebRTC DataChannel: 32 KiB chunks )═══► 5. ChunkStreamAssembler
                                                                     ├─ 1 file: bundle.incoming (64 KiB BufWriter)
                                                                     ├─ checkpoint received.bitmap on disconnect
                                                                     └─ 1 sync_all() at completion -> bundle.zip
                                                                 6. audit_bundle_zip -> storage/imports/compressed/collections/
                                                                 7. collection_ie imports into SQLite + globalEQPData
```

---

## 2. Files in This Module

| File | What It Owns |
| :--- | :--- |
| `session.rs` | Isolated session workspaces (`{edms_root}/temp/share/share_{id}/`), manifest persistence, `StagedBundleReader` (`O(1)` seek), `32 KiB` default chunk size, cleanup & TTL sweeps. |
| `aggregator.rs` | Copies selected collection EIDs from `globalEQPData/{EID}/` and generates `repoview-manifest.json` + `Tables-meta.md`. |
| `archive.rs` | Multi-threaded **Deflate Level 1** POSIX-normalized ZIP (`create_normalized_zip`), SHA-256 + path-traversal check (`audit_bundle_zip`), and placement into `storage/imports/compressed/collections/{collection}.zip`. |
| `chunker.rs` | `ChunkReader` (sender), `ChunkAssembler` (stateless per-chunk IPC assembly with `BitmapLockGuard`), and `ChunkStreamAssembler` (single open file + 64 KiB `BufWriter` + `received.bitmap` disconnect resume + single `sync_all()`). |
| `transfer.rs` | 10-state `TransferStatus` lifecycle and disk-persisted `TransferStore` (`transfer_state.json`). |
| `ipc_types.rs` | Typed Serde request/response structs for `edms-child` tasks (wired in `backend/compute/src/bin/child.rs`). |

---

## 3. Integrating With WebRTC & Webserver

1. **Why `32 KiB` Chunks?**  
   WebRTC SCTP DataChannels cap messages around `64 KiB`. `32 KiB` keeps chunks safely under that limit even with metadata headers.
2. **Sender Loop:**  
   Run `share_aggregate` (or `share_init_session`) once to build `bundle.zip` + `ShareManifest`, then stream slices with `StagedBundleReader` / `ChunkReader`.
3. **Receiver Loop (Avoid Per-Chunk Process Spawns):**  
   * **Recommended:** Keep one `ChunkStreamAssembler` (`ChunkAssembler::open_stream`) open in a single long-lived task (`rust-webserver` already depends on `compute`, or inside one `edms-child` session).
   * Writes sequentially into `parts/bundle.incoming` via a `64 KiB` `BufWriter`, checkpoints `received.bitmap` on drop/disconnect so interrupted transfers can resume via `missing_indices()`, and calls `sync_all()` once on `finish()`.
   * Note: `share_receive_chunk` in `child.rs` is kept working for stateless IPC calls/tests, but per-chunk process spawning should be avoided for large transfers.
4. **Handoff to `collection_ie`:**  
   Once `audit_bundle_zip` passes, `place_into_import()` moves `{collection}.zip` straight to `storage/imports/compressed/collections/`, ready for existing `collection_ie` import.

---

## 4. Run Tests & Benchmark Locally

```bash
cd backend/compute

# All compute unit tests (includes share::*)
cargo test --lib

# End-to-end edms-child IPC integration test
cargo test --test share_ipc_test

# Disk streaming & ZIP compression benchmark
cargo run --release --example share_bench
```
