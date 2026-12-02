// End-to-end IPC integration tests for EDMS Share tasks via the real `edms-child` binary.

use serde_json::{Value, json};
use std::fs;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;
use tempfile::tempdir;
use tokio::time::timeout;
use zip::ZipArchive;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

#[derive(Debug, Clone, serde::Deserialize)]
struct IpcCallback {
    task: String,
    result: Value,
    #[allow(dead_code)]
    elapsed_ms: u128,
    success: bool,
    error: Option<String>,
}

#[derive(Debug, serde::Serialize)]
struct IpcRequest {
    task: String,
    payload: Value,
    callback_port: u16,
}

struct MockCallbackServer {
    port: u16,
    rx: tokio::sync::mpsc::UnboundedReceiver<IpcCallback>,
}

impl MockCallbackServer {
    async fn start() -> Self {
        use warp::Filter;

        let port = portpicker::pick_unused_port().expect("No free port");
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<IpcCallback>();

        let route = warp::path("internal")
            .and(warp::path("callback"))
            .and(warp::post())
            .and(warp::body::json())
            .map(move |cb: IpcCallback| {
                let _ = tx.send(cb);
                warp::reply::with_status("OK", warp::http::StatusCode::OK)
            });

        tokio::spawn(async move {
            warp::serve(route).run(([127, 0, 0, 1], port)).await;
        });

        tokio::time::sleep(Duration::from_millis(80)).await;
        Self { port, rx }
    }

    async fn call_child(
        &mut self,
        child_bin: &PathBuf,
        edms_root: &std::path::Path,
        task: &str,
        payload: Value,
    ) -> Result<IpcCallback, Box<dyn std::error::Error + Send + Sync>> {
        let req = IpcRequest {
            task: task.to_string(),
            payload,
            callback_port: self.port,
        };
        let req_line = serde_json::to_string(&req)?;

        let mut child = Command::new(child_bin)
            .env("EDMS_ROOT", edms_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;

        if let Some(mut stdin) = child.stdin.take() {
            writeln!(stdin, "{req_line}")?;
            stdin.flush()?;
        }

        let cb = timeout(Duration::from_secs(15), self.rx.recv())
            .await?
            .ok_or("callback channel closed before receiving IPC response")?;

        let status = child.wait()?;
        if !status.success() {
            return Err(format!("edms-child exited with non-zero status: {status}").into());
        }
        assert_eq!(cb.task, task, "callback task name mismatch");
        Ok(cb)
    }
}

fn find_or_build_child_bin() -> Result<PathBuf, Box<dyn std::error::Error + Send + Sync>> {
    // Cargo sets CARGO_BIN_EXE_edms-child for integration tests and guarantees
    // the binary is freshly compiled before running the test suite.
    Ok(PathBuf::from(env!("CARGO_BIN_EXE_edms-child")))
}

#[tokio::test]
async fn test_share_full_ipc_pipeline_end_to_end() -> TestResult {
    let child_bin = find_or_build_child_bin()?;
    let mut server = MockCallbackServer::start().await;

    let tmp = tempdir()?;
    let src_root = tmp.path().join("src_edms");
    let dst_root = tmp.path().join("dst_edms");
    fs::create_dir_all(&src_root)?;
    fs::create_dir_all(&dst_root)?;

    // Seed live EQP data on source EDMS for two endpoints
    let eqp_a = src_root.join("storage").join("globalEQPData").join("E0001-AAA");
    let eqp_b = src_root.join("storage").join("globalEQPData").join("E0002-BBB");
    fs::create_dir_all(&eqp_a)?;
    fs::create_dir_all(&eqp_b)?;
    fs::write(eqp_a.join("qp1_request.json"), br#"{"method":"GET","url":"https://api.example.com/a"}"#)?;
    fs::write(eqp_a.join("qp1_response.json"), br#"{"status":200,"body":"ok-a"}"#)?;
    fs::write(eqp_b.join("qp1_request.json"), br#"{"method":"POST","url":"https://api.example.com/b"}"#)?;

    // 1. Source: share_init_session (empty session, small chunk_size=256 to exercise multi-chunk)
    let init_cb = server
        .call_child(
            &child_bin,
            &src_root,
            "share_init_session",
            json!({
                "collection_name": "payments_share_test",
                "chunk_size": 256,
                "edms_root": src_root.to_string_lossy(),
            }),
        )
        .await?;
    assert!(init_cb.success, "init failed: {:?}", init_cb.error);
    let session_id = init_cb.result["session_id"].as_str().unwrap().to_string();
    assert_eq!(init_cb.result["chunk_size"], 256);

    // 2. Source: initialize TransferRecord & advance Created -> Aggregating
    let ts_init_cb = server
        .call_child(
            &child_bin,
            &src_root,
            "share_transfer_state",
            json!({
                "session_id": session_id,
                "edms_root": src_root.to_string_lossy(),
                "init": {
                    "collection_name": "payments_share_test",
                    "source_edms_id": "edms-src-1",
                    "destination_edms_id": "edms-dst-1",
                },
                "update": {
                    "advance_to_status": "aggregating",
                }
            }),
        )
        .await?;
    assert!(ts_init_cb.success, "transfer init failed: {:?}", ts_init_cb.error);
    assert_eq!(ts_init_cb.result["status"], "aggregating");

    // 3. Source: share_aggregate (auto-packages staged/ into normalized bundle.zip)
    let agg_cb = server
        .call_child(
            &child_bin,
            &src_root,
            "share_aggregate",
            json!({
                "session_id": session_id,
                "collection_name": "payments_share_test",
                "endpoint_ids": ["E0001-AAA", "E0002-BBB", "E9999-MISSING"],
                "edms_root": src_root.to_string_lossy(),
            }),
        )
        .await?;
    assert!(agg_cb.success, "aggregate failed: {:?}", agg_cb.error);
    assert_eq!(agg_cb.result["eids_copied"], 2);
    assert_eq!(agg_cb.result["files_copied"], 3);
    assert_eq!(agg_cb.result["missing_eids"], json!(["E9999-MISSING"]));

    let bundle_checksum = agg_cb.result["bundle_checksum"].as_str().unwrap().to_string();
    let bundle_size = agg_cb.result["bundle_size"].as_u64().unwrap();
    let total_chunks = agg_cb.result["total_chunks"].as_u64().unwrap() as u32;
    assert!(total_chunks > 1, "expected multi-chunk bundle at 256B chunk size, got {total_chunks}");

    // Advance transfer record through Staged -> Chunking -> Transferring
    for next in ["staged", "chunking", "transferring"] {
        let mut upd = json!({ "advance_to_status": next });
        if next == "staged" {
            upd["archive_size"] = json!(bundle_size);
            upd["archive_checksum"] = json!(bundle_checksum);
            upd["total_chunk_count"] = json!(total_chunks);
        }
        let cb = server
            .call_child(
                &child_bin,
                &src_root,
                "share_transfer_state",
                json!({
                    "session_id": session_id,
                    "edms_root": src_root.to_string_lossy(),
                    "update": upd,
                }),
            )
            .await?;
        assert!(cb.success, "advance to {next} failed: {:?}", cb.error);
    }

    // 4. Read all chunks from source using O(1) seek and deliver them OUT OF ORDER to destination
    let mut read_chunks = Vec::new();
    for idx in 0..total_chunks {
        let rc = server
            .call_child(
                &child_bin,
                &src_root,
                "share_read_chunk",
                json!({
                    "session_id": session_id,
                    "chunk_index": idx,
                    "edms_root": src_root.to_string_lossy(),
                }),
            )
            .await?;
        assert!(rc.success, "read chunk {idx} failed: {:?}", rc.error);
        assert_eq!(rc.result["chunk_index"], idx);
        assert_eq!(rc.result["total_chunks"], total_chunks);
        assert_eq!(rc.result["is_last"], idx + 1 == total_chunks);
        read_chunks.push(rc.result);
    }

    // Deliver in reverse order to exercise out-of-order reassembly
    for (pos, chunk) in read_chunks.iter().rev().enumerate() {
        let rx_cb = server
            .call_child(
                &child_bin,
                &dst_root,
                "share_receive_chunk",
                json!({
                    "session_id": session_id,
                    "chunk_index": chunk["chunk_index"],
                    "total_chunks": chunk["total_chunks"],
                    "offset": chunk["offset"],
                    "data_b64": chunk["data_b64"],
                    "checksum": chunk["checksum"],
                    "is_last": chunk["is_last"],
                    "edms_root": dst_root.to_string_lossy(),
                }),
            )
            .await?;
        assert!(rx_cb.success, "receive chunk failed: {:?}", rx_cb.error);
        let expected_done = pos + 1 == total_chunks as usize;
        assert_eq!(rx_cb.result["is_complete"], expected_done);
        assert_eq!(rx_cb.result["received_count"], (pos + 1) as u64);

        // Check resume status right after the first chunk arrives out-of-order
        if pos == 0 {
            let resume_cb = server
                .call_child(
                    &child_bin,
                    &dst_root,
                    "share_resume_status",
                    json!({
                        "session_id": session_id,
                        "total_chunks": total_chunks,
                        "edms_root": dst_root.to_string_lossy(),
                    }),
                )
                .await?;
            assert!(resume_cb.success, "resume_status failed: {:?}", resume_cb.error);
            assert_eq!(resume_cb.result["received_count"], 1);
            assert_eq!(resume_cb.result["is_complete"], false);
            assert_eq!(
                resume_cb.result["missing_indices"].as_array().unwrap().len(),
                (total_chunks - 1) as usize
            );
        }
    }

    // Update source chunk counters cleanly
    let counter_cb = server
        .call_child(
            &child_bin,
            &src_root,
            "share_transfer_state",
            json!({
                "session_id": session_id,
                "edms_root": src_root.to_string_lossy(),
                "update": {
                    "add_chunks_generated": total_chunks,
                    "add_chunks_sent": total_chunks,
                    "add_chunks_acknowledged": total_chunks,
                    "add_chunks_verified": total_chunks,
                }
            }),
        )
        .await?;
    assert!(counter_cb.success);
    assert_eq!(counter_cb.result["chunks_sent"], total_chunks);
    assert_eq!(counter_cb.result["chunks_verified"], total_chunks);

    // 5. Destination: share_reassemble (verifies SHA-256, audits ZIP, places in storage/imports/compressed/collections/)
    let reasm_cb = server
        .call_child(
            &child_bin,
            &dst_root,
            "share_reassemble",
            json!({
                "session_id": session_id,
                "total_chunks": total_chunks,
                "expected_checksum": bundle_checksum,
                "collection_name": "payments_share_test",
                "edms_root": dst_root.to_string_lossy(),
            }),
        )
        .await?;
    assert!(reasm_cb.success, "reassemble failed: {:?}", reasm_cb.error);
    assert_eq!(reasm_cb.result["computed_checksum"], bundle_checksum);
    assert_eq!(reasm_cb.result["has_manifest"], true);

    let placed_path = PathBuf::from(reasm_cb.result["placed_path"].as_str().unwrap());
    assert!(placed_path.is_file(), "placed ZIP missing at {}", placed_path.display());
    assert!(placed_path.ends_with(
        PathBuf::from("storage")
            .join("imports")
            .join("compressed")
            .join("collections")
            .join("payments_share_test.zip")
    ));

    // Verify placed ZIP contents & POSIX '/' separators
    let mut archive = ZipArchive::new(fs::File::open(&placed_path)?)?;
    let mut found_qp = false;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        assert!(!entry.name().contains('\\'), "ZIP entry has backslash: {}", entry.name());
        if entry.name() == "globalEQPData/E0001-AAA/qp1_response.json" {
            let mut content = String::new();
            entry.read_to_string(&mut content)?;
            assert_eq!(content, r#"{"status":200,"body":"ok-a"}"#);
            found_qp = true;
        }
    }
    assert!(found_qp, "expected globalEQPData/E0001-AAA/qp1_response.json inside placed ZIP");

    // 6. Negative security/integrity checks through real IPC
    // 6a. Path traversal in session_id
    let bad_sess = server
        .call_child(
            &child_bin,
            &dst_root,
            "share_receive_chunk",
            json!({
                "session_id": "../escape",
                "chunk_index": 0,
                "total_chunks": 1,
                "data_b64": "AQID",
                "checksum": "deadbeef",
                "edms_root": dst_root.to_string_lossy(),
            }),
        )
        .await?;
    assert!(!bad_sess.success);
    assert!(bad_sess.error.unwrap_or_default().contains("Invalid session ID"));

    // 6b. Corrupt chunk payload rejected
    let bad_chunk = server
        .call_child(
            &child_bin,
            &dst_root,
            "share_receive_chunk",
            json!({
                "session_id": "corrupt-test",
                "chunk_index": 0,
                "total_chunks": 2,
                "data_b64": "AQID",
                "checksum": "0000000000000000000000000000000000000000000000000000000000000000",
                "edms_root": dst_root.to_string_lossy(),
            }),
        )
        .await?;
    assert!(!bad_chunk.success);
    assert!(bad_chunk.error.unwrap_or_default().to_lowercase().contains("checksum mismatch"));

    // 6c. Incomplete reassembly rejected (0 parts present, expects 2)
    let incomplete = server
        .call_child(
            &child_bin,
            &dst_root,
            "share_reassemble",
            json!({
                "session_id": "corrupt-test",
                "total_chunks": 2,
                "expected_checksum": "0000",
                "collection_name": "bad_col",
                "edms_root": dst_root.to_string_lossy(),
            }),
        )
        .await?;
    assert!(!incomplete.success);
    assert!(incomplete.error.unwrap_or_default().to_lowercase().contains("incomplete"));

    // 7. Workspace cleanup: targeted removal on src_root & sweep on dst_root
    let src_session_dir = src_root
        .join("temp")
        .join("share")
        .join(format!("share_{session_id}"));
    assert!(src_session_dir.is_dir());

    let cleanup_src = server
        .call_child(
            &child_bin,
            &src_root,
            "share_cleanup",
            json!({
                "session_id": session_id,
                "edms_root": src_root.to_string_lossy(),
            }),
        )
        .await?;
    assert!(cleanup_src.success, "cleanup_src failed: {:?}", cleanup_src.error);
    assert_eq!(cleanup_src.result["session_removed"], true);
    assert!(!src_session_dir.exists());

    let cleanup_dst = server
        .call_child(
            &child_bin,
            &dst_root,
            "share_cleanup",
            json!({
                "max_age_secs": 0,
                "edms_root": dst_root.to_string_lossy(),
            }),
        )
        .await?;
    assert!(cleanup_dst.success, "cleanup_dst failed: {:?}", cleanup_dst.error);
    assert!(
        cleanup_dst.result["expired_removed"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str() == Some(session_id.as_str()))
    );

    Ok(())
}
