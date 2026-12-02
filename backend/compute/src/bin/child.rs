//! edms-child — IPC child process for endpoint_mng_sys
//!
//! Reads one IpcRequest JSON line from stdin.
//! Dispatches to the appropriate handler.
//! POSTs IpcCallback result back to parent's /internal/callback.
//! Exits.

use serde_json::{json, Value};
use std::io::{self};
use std::time::Instant;

// Re-use all the handler inner functions and request types
use compute::api::handlers::{
    BookmarkRequest, CrudOperationsRequest, EndpointWriteRequest, ExportCollectionRequest,
    ExportMergeRequest, FileConversionRequest, HeadersDoc, ImportZipRequest,
    MarkActiveFolderRequest, MarkdownRequest, MetaRequest, RequestDoc, ResponseDoc, RunTestRequest,
    StaticCreateRequest, StaticExportRequest, compute_crud_operations_inner, convert_to_html_inner,
    convert_to_markdown_inner, convert_to_pdf_inner, create_static_inner, export_bookmarks_inner,
    export_collection_inner, export_merge_inner, export_static_inner, generate_markdown_inner,
    generate_meta_inner, import_zip_inner, mark_active_folder_inner, run_test_inner,
    write_endpoint_inner, write_headers_inner, write_request_inner, write_response_inner,
    tagops_merge_inner, tagops_create_inner, tagops_bulk_add_inner,
    tagops_bulk_remove_inner, tagops_rename_inner,
    remove_url_prefix_inner, RemoveUrlRequest,
    table_view_scan_inner, TableViewScanRequest,
    table_view_format_check_inner, TableViewFormatCheckRequest,
    table_view_move_inner, TableViewMoveRequest,
    table_view_takeout_inner, TableViewTakeoutRequest,
    audit_orphaned_eids_inner, AuditRequest,
    purge_orphaned_eids_inner, PurgeRequest,
};
use compute::tagops::{
    MergeRequest as TagMergeRequest, CreateFromTagsRequest,
    BulkTagRequest, RenameTagRequest,
};

// ── Share subsystem ──────────────────────────────────────────────────────────
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use compute::share::{
    aggregator::{AggregateConfig, EndpointEntry, aggregate_collection},
    archive::{audit_bundle_zip, place_into_import},
    chunker::{Chunk, ChunkAssembler, ChunkReader},
    ipc_types::{
        ShareAggregateRequest, ShareAggregateResponse,
        ShareCleanupRequest, ShareCleanupResponse,
        ShareInitSessionRequest, ShareInitSessionResponse,
        ShareReadChunkRequest, ShareReadChunkResponse,
        ShareReassembleRequest, ShareReassembleResponse,
        ShareReceiveChunkRequest, ShareReceiveChunkResponse,
        ShareResumeStatusRequest, ShareResumeStatusResponse,
        ShareTransferStateRequest, ShareTransferStateResponse,
        TransferUpdatePayload,
    },
    session::{
        SessionInitConfig, ShareError, ShareManifest, ShareSessionManager, ShareSource,
        StagedBundleReader, validate_collection_name,
    },
    transfer::{TransferRecord, TransferStatus, TransferStore},
};

// IpcRequest/IpcCallback are defined in Tara's ipc.rs.
// We redefine them here — they just need to match the JSON shape.
#[derive(serde::Deserialize)]
struct IpcRequest {
    task: String,
    payload: Value,
    callback_port: u16,
}

#[derive(serde::Serialize)]
struct IpcCallback {
    task: String,
    result: Value,
    elapsed_ms: u128,
    success: bool,
    error: Option<String>,
}

#[tokio::main]
async fn main() {
    use std::io::Read;
    // Log process ID for debugging
    eprintln!("[child] PID: {}", std::process::id());

    // Log current working directory
    eprintln!(
        "[child] Current dir: {:?}",
        std::env::current_dir().unwrap_or_default()
    );
    let mut buffer = String::new();
    io::stdin()
        .read_to_string(&mut buffer)
        .expect("failed to read stdin");

    let request: IpcRequest = serde_json::from_str(&buffer).expect("JSON parse error");

    // --- FIX STARTS HERE ---
    // 1. Get the absolute path to ensure we are in the right spot
    // Match the parent webserver's Docker storage configuration. Falling
    // back keeps the child usable in local, non-Docker development.
    let root = std::env::var_os("EDMS_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(compute::folder_manager::default_root_path);
    eprintln!("[DEBUG] Using root path: {:?}", root);
    // 2. Force create the base structure
    compute::folder_manager::verify_and_init(&root).expect("Init failed");

    // 3. If the task is mark_active_folder, we MUST ensure the subfolder exists
    if request.task == "mark_active_folder" {
        let folder_name = request.payload["folder_name"].as_str().unwrap_or("");
        // We force create the source folder so mark_active_folder doesn't crash
        let source_path = root.join("session-backup").join(folder_name);
        if !source_path.exists() {
            std::fs::create_dir_all(&source_path).expect("Failed to create source");
            // Create a dummy file so the folder isn't totally empty if needed
            std::fs::write(source_path.join(".gitkeep"), "").ok();
        }
    }
    let task = request.task.clone();
    let port = request.callback_port;
    let started_at = Instant::now();

    // 4. Dispatch to the right inner handler
    let view_type = request
        .payload
        .get("view_type")
        .or_else(|| request.payload.get("ViewType"))
        .cloned();

    // RepoView/WebView Import-Export jobs report progress while they run, so
    // they need the callback port; everything else just returns a result.
    let (success, mut result, error) = if is_view_io_task(&task) {
        dispatch_view_io(&task, request.payload, port).await
    } else {
        dispatch(&task, request.payload).await
    };

    // Preserve ViewType in callback result if specified in request payload
    if let Some(vt) = view_type {
        if let Some(obj) = result.as_object_mut() {
            obj.insert("view_type".to_string(), vt);
        }
    }

    let elapsed_ms = started_at.elapsed().as_millis();

    // 5. POST result back to parent
    let callback = IpcCallback {
        task: task.clone(),
        result,
        elapsed_ms,
        success,
        error,
    };

    let url = format!("http://127.0.0.1:{}/internal/callback", port);
    let client = reqwest::Client::new();

    if let Err(e) = client.post(&url).json(&callback).send().await {
        eprintln!("[edms-child] Failed to POST callback to {url}: {e}");
        std::process::exit(1);
    }

    eprintln!(
        "[edms-child] task='{}' done in {}ms, callback sent",
        task, elapsed_ms
    );
}
// ── RepoView / WebView Import-Export jobs ─────────────────────────────────
//
// The webserver gives each a `job_id` and expects it back in `result.job_id`
// - on failure too, which is why a failure here still carries a result.
// Progress goes out as extra callbacks with task `view_io_progress`.

fn is_view_io_task(task: &str) -> bool {
    matches!(
        task,
        "view_takeout" | "view_import_copy" | "view_unzip" | "view_table_check" | "collection_merge" | "collection_duplicate"
    )
}

async fn dispatch_view_io(task: &str, payload: Value, port: u16) -> (bool, Value, Option<String>) {
    let job_id = payload
        .get("job_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let fail = |e: String| (false, json!({ "job_id": job_id }), Some(e));

    match task {
        "view_takeout" => {
            let req: compute::view_io::ViewTakeoutRequest = match serde_json::from_value(payload) {
                Ok(r) => r,
                Err(e) => return fail(format!("payload deserialise error: {e}")),
            };
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
            let poster = tokio::spawn(post_progress(port, job_id.clone(), rx));
            let worked = tokio::task::spawn_blocking(move || {
                let mut report = |p: Value| {
                    let _ = tx.send(p);
                };
                compute::view_io::run_takeout(&req, &mut report)
            })
            .await;
            // the sender died with the worker, so the poster drains and ends
            let _ = poster.await;
            match worked {
                Ok(Ok(mut result)) => {
                    result["job_id"] = json!(job_id);
                    (true, result, None)
                }
                Ok(Err(e)) => fail(e),
                Err(e) => fail(e.to_string()),
            }
        }
        "view_import_copy" => {
            let req: compute::view_io::ViewImportCopyRequest = match serde_json::from_value(payload) {
                Ok(r) => r,
                Err(e) => return fail(format!("payload deserialise error: {e}")),
            };
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
            let poster = tokio::spawn(post_progress(port, job_id.clone(), rx));
            let worked = tokio::task::spawn_blocking(move || {
                let mut report = |p: Value| {
                    let _ = tx.send(p);
                };
                compute::view_io::run_import_copy(&req, &mut report)
            })
            .await;
            let _ = poster.await;
            match worked {
                Ok(Ok(mut result)) => {
                    result["job_id"] = json!(job_id);
                    (true, result, None)
                }
                Ok(Err(e)) => fail(e),
                Err(e) => fail(e.to_string()),
            }
        }
        "view_unzip" => {
            let req: compute::view_io::ViewUnzipRequest = match serde_json::from_value(payload) {
                Ok(r) => r,
                Err(e) => return fail(format!("payload deserialise error: {e}")),
            };
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
            let poster = tokio::spawn(post_progress(port, job_id.clone(), rx));
            let worked = tokio::task::spawn_blocking(move || {
                let mut report = |p: Value| {
                    let _ = tx.send(p);
                };
                compute::view_io::run_unzip(&req, &mut report)
            })
            .await;
            let _ = poster.await;
            match worked {
                Ok(Ok(mut result)) => {
                    result["job_id"] = json!(job_id);
                    (true, result, None)
                }
                Ok(Err(e)) => fail(e),
                Err(e) => fail(e.to_string()),
            }
        }
        "view_table_check" => {
            let req: compute::view_io::ViewCheckRequest = match serde_json::from_value(payload) {
                Ok(r) => r,
                Err(e) => return fail(format!("payload deserialise error: {e}")),
            };
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
            let poster = tokio::spawn(post_progress(port, job_id.clone(), rx));
            let worked = tokio::task::spawn_blocking(move || {
                let mut report = |p: Value| {
                    let _ = tx.send(p);
                };
                compute::view_io::run_check(&req, &mut report)
            })
            .await;
            let _ = poster.await;
            match worked {
                Ok(Ok(mut result)) => {
                    result["job_id"] = json!(job_id);
                    (true, result, None)
                }
                Ok(Err(e)) => fail(e),
                Err(e) => fail(e.to_string()),
            }
        }
        // Merge collections (whole, or only the endpoints carrying chosen
        // tags) into a new or existing collection. No progress reports: it
        // is quick, and the result says what happened.
        "collection_merge" => {
            let req: compute::tagops::collection_merge::CollectionMergeRequest = match serde_json::from_value(payload) {
                Ok(r) => r,
                Err(e) => return fail(format!("payload deserialise error: {e}")),
            };
            let worked = tokio::task::spawn_blocking(move || compute::tagops::collection_merge::run_collection_merge(&req)).await;
            match worked {
                Ok(Ok(mut result)) => {
                    result["job_id"] = json!(job_id);
                    (true, result, None)
                }
                Ok(Err(e)) => fail(e),
                Err(e) => fail(e.to_string()),
            }
        }
        // Duplicate a collection: a new collection with a copy of everything
        // in it. Quick, so no progress reports; the result says what was copied.
        "collection_duplicate" => {
            let req: compute::tagops::collection_duplicate::CollectionDuplicateRequest = match serde_json::from_value(payload) {
                Ok(r) => r,
                Err(e) => return fail(format!("payload deserialise error: {e}")),
            };
            let worked = tokio::task::spawn_blocking(move || compute::tagops::collection_duplicate::run_collection_duplicate(&req)).await;
            match worked {
                Ok(Ok(mut result)) => {
                    result["job_id"] = json!(job_id);
                    (true, result, None)
                }
                Ok(Err(e)) => fail(e),
                Err(e) => fail(e.to_string()),
            }
        }
        other => fail(format!("unknown task: '{other}'")),
    }
}

async fn post_progress(port: u16, job_id: String, mut rx: tokio::sync::mpsc::UnboundedReceiver<Value>) {
    let url = format!("http://127.0.0.1:{port}/internal/callback");
    let client = reqwest::Client::new();
    while let Some(progress) = rx.recv().await {
        let callback = IpcCallback {
            task: "view_io_progress".to_string(),
            result: json!({ "job_id": job_id, "progress": progress }),
            elapsed_ms: 0,
            success: true,
            error: None,
        };
        // Progress is best effort: a lost one must never fail the job.
        let _ = client.post(&url).json(&callback).send().await;
    }
}

async fn dispatch(task: &str, payload: Value) -> (bool, Value, Option<String>) {
    match task {
        "export_collection" => {
            run(payload, |p: ExportCollectionRequest| {
                export_collection_inner(p)
            })
            .await
        }

        "export_merge" => run(payload, |p: ExportMergeRequest| export_merge_inner(p)).await,

        "import_zip" => run(payload, |p: ImportZipRequest| import_zip_inner(p)).await,

        "export_bookmarks" => run(payload, |p: BookmarkRequest| export_bookmarks_inner(p)).await,

        "create_static" => run(payload, |p: StaticCreateRequest| create_static_inner(p)).await,

        "export_static" => run(payload, |p: StaticExportRequest| export_static_inner(p)).await,

        // File-conversion recipe: deserialize the three-field payload, call the
        // matching compute function, then send its output_path in the callback.
        "convert_to_pdf" => run(payload, |p: FileConversionRequest| convert_to_pdf_inner(p)).await,

        "convert_to_html" => {
            run(payload, |p: FileConversionRequest| convert_to_html_inner(p)).await
        }

        "convert_to_markdown" => {
            run(payload, |p: FileConversionRequest| {
                convert_to_markdown_inner(p)
            })
            .await
        }

        "generate_markdown" => run(payload, |p: MarkdownRequest| generate_markdown_inner(p)).await,

        "generate_meta" => run(payload, |p: MetaRequest| generate_meta_inner(p)).await,

        "write_endpoint" => run(payload, |p: EndpointWriteRequest| write_endpoint_inner(p)).await,

        "write_request" => run(payload, |p: RequestDoc| write_request_inner(p)).await,

        "write_response" => run(payload, |p: ResponseDoc| write_response_inner(p)).await,

        "write_headers" => run(payload, |p: HeadersDoc| write_headers_inner(p)).await,

        "compute_crud_operations" => {
            run(payload, |p: CrudOperationsRequest| {
                compute_crud_operations_inner(p)
            })
            .await
        }

        "mark_active_folder" => {
            run(payload, |p: MarkActiveFolderRequest| async move {
                mark_active_folder_inner(p)
                    .await
                    .and_then(|r| serde_json::to_string(&r).map_err(|e| e.to_string()))
            })
            .await
        }

        "run_test" => run(payload, |p: RunTestRequest| run_test_inner(p)).await,

        // Dev API, collections: the result is an `ApiResult` (plus `job_id`).
        // A failure is reported inside it, with its own status code, so the
        // callback itself is always a success.
        "api_collections_insert" | "api_collections_test_and_insert" => {
            (true, compute::collections_ops::run_task(payload).await, None)
        }

        // ── Tag operations ──────────────────────────────────────────────────
        // Each task receives a typed payload that includes db_path.
        // The inner fn runs on a blocking thread and returns the Activity Log
        // serialised as a JSON string, which becomes the IPC result value.

        "tagops_merge" => {
            run(payload, |p: TagMergeRequest| tagops_merge_inner(p)).await
        }

        "tagops_create_from_tags" => {
            run(payload, |p: CreateFromTagsRequest| tagops_create_inner(p)).await
        }

        "tagops_bulk_add" => {
            run(payload, |p: BulkTagRequest| tagops_bulk_add_inner(p)).await
        }

        "tagops_bulk_remove" => {
            run(payload, |p: BulkTagRequest| tagops_bulk_remove_inner(p)).await
        }

        "tagops_rename" => {
            run(payload, |p: RenameTagRequest| tagops_rename_inner(p)).await
        }

        "remove_url_prefix" => {
            run(payload, |p: RemoveUrlRequest| remove_url_prefix_inner(p)).await
        }

        "table_view_scan" => {
            run(payload, |p: TableViewScanRequest| table_view_scan_inner(p)).await
        }

        "table_view_format_check" => {
            run(payload, |p: TableViewFormatCheckRequest| table_view_format_check_inner(p)).await
        }

        "table_view_move" => {
            run(payload, |p: TableViewMoveRequest| table_view_move_inner(p)).await
        }

        "table_view_takeout" => {
            run(payload, |p: TableViewTakeoutRequest| table_view_takeout_inner(p)).await
        }

        "audit_orphaned_eids" => {
            run(payload, |p: AuditRequest| audit_orphaned_eids_inner(p)).await
        }

        "purge_orphaned_eids" => {
            run(payload, |p: PurgeRequest| purge_orphaned_eids_inner(p)).await
        }

        // Dev API: /api/history/
        "api_history_test" => run(payload, compute::devapi::history::history_ops_inner).await,

        // ── Share subsystem ──────────────────────────────────────────────────
        // These tasks are called by the Relay Server to drive collection
        // sharing from source EDMS → (WebRTC) → destination EDMS.
        // Every handler is synchronous (pure FS), so we run on a blocking
        // thread and return a JSON-serialized ShareIpcResult.

        "share_init_session" => {
            share_init_session(payload).await
        }

        "share_aggregate" => {
            share_aggregate(payload).await
        }

        "share_read_chunk" => {
            share_read_chunk(payload).await
        }

        "share_receive_chunk" => {
            share_receive_chunk(payload).await
        }

        "share_reassemble" => {
            share_reassemble(payload).await
        }

        "share_transfer_state" => {
            share_transfer_state(payload).await
        }

        "share_resume_status" => {
            share_resume_status(payload).await
        }

        "share_cleanup" => {
            share_cleanup(payload).await
        }

        unknown => {
            let msg = format!("unknown task: '{}'", unknown);
            eprintln!("[edms-child] {msg}");
            (false, Value::Null, Some(msg))
        }
    }
}

// Generic helper — deserialises payload, runs the future, returns IPC triple
async fn run<T, F, Fut>(payload: Value, f: F) -> (bool, Value, Option<String>)
where
    T: serde::de::DeserializeOwned,
    F: FnOnce(T) -> Fut,
    Fut: std::future::Future<Output = Result<String, String>>,
{
    let typed: T = match serde_json::from_value(payload) {
        Ok(v) => v,
        Err(e) => {
            return (
                false,
                Value::Null,
                Some(format!("payload deserialise error: {e}")),
            );
        }
    };

    match f(typed).await {
        Ok(msg) => {
            let val: serde_json::Value =
                serde_json::from_str(&msg).unwrap_or(serde_json::json!({ "message": msg }));
            (true, val, None)
        }
        Err(e) => (false, Value::Null, Some(e)),
    }
}

// ── Share handler helpers ────────────────────────────────────────────────────
//
// Each handler validates session/collection paths via `ShareSessionManager`,
// runs blocking filesystem work on `spawn_blocking`, and maps results directly
// to `(success, result, error)` matching the `IpcCallback` contract.

fn ipc_ok<T: serde::Serialize>(data: T) -> (bool, Value, Option<String>) {
    match serde_json::to_value(data) {
        Ok(val) => (true, val, None),
        Err(e) => (false, Value::Null, Some(format!("response serialize error: {e}"))),
    }
}

fn ipc_err(msg: impl Into<String>) -> (bool, Value, Option<String>) {
    (false, Value::Null, Some(msg.into()))
}

fn resolve_edms_root(explicit: Option<&str>) -> std::path::PathBuf {
    match explicit {
        Some(p) if !p.trim().is_empty() => std::path::PathBuf::from(p),
        _ => std::env::var_os("EDMS_ROOT")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(compute::folder_manager::default_root_path),
    }
}

/// `share_init_session` — create an isolated share session workspace, optionally
/// normalizing a ZIP archive or takeout directory into `bundle.zip`, and persist `manifest.json`.
async fn share_init_session(payload: Value) -> (bool, Value, Option<String>) {
    let req: ShareInitSessionRequest = match serde_json::from_value(payload) {
        Ok(r) => r,
        Err(e) => return ipc_err(format!("payload deserialise error: {e}")),
    };

    tokio::task::spawn_blocking(move || {
        let edms_root = resolve_edms_root(req.edms_root.as_deref());

        let source = match (&req.source_zip_path, &req.source_dir_path) {
            (Some(_), Some(_)) => {
                return ipc_err("supply either source_zip_path or source_dir_path, not both");
            }
            (Some(p), None) => Some(ShareSource::ZipFile(std::path::PathBuf::from(p))),
            (None, Some(p)) => Some(ShareSource::Directory(std::path::PathBuf::from(p))),
            (None, None) => None,
        };

        let config = SessionInitConfig {
            session_id: req.session_id.clone(),
            collection_name: req.collection_name.clone(),
            chunk_size: req.chunk_size,
            source,
        };

        let mgr = ShareSessionManager::from_edms_root(&edms_root);
        match mgr.init_session(config) {
            Ok(session) => ipc_ok(ShareInitSessionResponse {
                session_id: session.manifest.session_id,
                session_dir: session.session_dir.to_string_lossy().to_string(),
                collection_name: session.manifest.collection_name,
                chunk_size: session.manifest.chunk_size,
                bundle_path: session
                    .staged_bundle_path
                    .map(|p| p.to_string_lossy().to_string()),
                bundle_checksum: session.manifest.file_checksum,
                bundle_size: session.manifest.total_file_size,
                total_chunks: session.manifest.total_chunks,
            }),
            Err(e) => ipc_err(e.to_string()),
        }
    })
    .await
    .unwrap_or_else(|e| ipc_err(format!("task panicked: {e}")))
}

/// `share_aggregate` — copy EQP data files for the requested endpoints into
/// `{session_dir}/staged/`, and by default package them into normalized `bundle.zip`.
async fn share_aggregate(payload: Value) -> (bool, Value, Option<String>) {
    let req: ShareAggregateRequest = match serde_json::from_value(payload) {
        Ok(r) => r,
        Err(e) => return ipc_err(format!("payload deserialise error: {e}")),
    };

    tokio::task::spawn_blocking(move || {
        let edms_root = resolve_edms_root(req.edms_root.as_deref());
        let mgr = ShareSessionManager::from_edms_root(&edms_root);
        let session_dir = match mgr.resolve_session_dir(&req.session_id) {
            Ok(d) => d,
            Err(e) => return ipc_err(e.to_string()),
        };
        if !session_dir.is_dir() {
            return ipc_err(format!("share session not found: {}", req.session_id));
        }

        let endpoints = if !req.endpoints.is_empty() {
            req.endpoints
        } else {
            req.endpoint_ids
                .into_iter()
                .map(|eid| EndpointEntry {
                    eid,
                    endpoint_url: None,
                })
                .collect()
        };

        let eqp_root = edms_root.join("storage").join("globalEQPData");
        let config = AggregateConfig {
            session_dir: session_dir.clone(),
            collection_name: req.collection_name,
            eqp_root,
            endpoints,
            extra_manifest_meta: req.extra_manifest_meta,
        };

        let agg = match aggregate_collection(config) {
            Ok(r) => r,
            Err(e) => return ipc_err(e.to_string()),
        };

        if req.stage_bundle {
            match mgr.stage_source(&req.session_id, ShareSource::Directory(agg.staged_dir)) {
                Ok(manifest) => {
                    let bundle_path = manifest
                        .staged_file_name
                        .as_deref()
                        .map(|name| session_dir.join(name).to_string_lossy().to_string());
                    ipc_ok(ShareAggregateResponse {
                        session_id: req.session_id,
                        eids_copied: agg.eids_copied,
                        files_copied: agg.files_copied,
                        missing_eids: agg.missing_eids,
                        bundle_path,
                        bundle_checksum: manifest.file_checksum,
                        bundle_size: manifest.total_file_size,
                        total_chunks: manifest.total_chunks,
                    })
                }
                Err(e) => ipc_err(e.to_string()),
            }
        } else {
            ipc_ok(ShareAggregateResponse {
                session_id: req.session_id,
                eids_copied: agg.eids_copied,
                files_copied: agg.files_copied,
                missing_eids: agg.missing_eids,
                bundle_path: None,
                bundle_checksum: None,
                bundle_size: None,
                total_chunks: None,
            })
        }
    })
    .await
    .unwrap_or_else(|e| ipc_err(format!("task panicked: {e}")))
}

/// `share_read_chunk` — O(1) seek and read of a single chunk from the staged bundle.
async fn share_read_chunk(payload: Value) -> (bool, Value, Option<String>) {
    let req: ShareReadChunkRequest = match serde_json::from_value(payload) {
        Ok(r) => r,
        Err(e) => return ipc_err(format!("payload deserialise error: {e}")),
    };

    tokio::task::spawn_blocking(move || {
        let edms_root = resolve_edms_root(req.edms_root.as_deref());
        let mgr = ShareSessionManager::from_edms_root(&edms_root);
        let session_dir = match mgr.resolve_session_dir(&req.session_id) {
            Ok(d) => d,
            Err(e) => return ipc_err(e.to_string()),
        };
        let mut manifest = match mgr.load_manifest(&req.session_id) {
            Ok(m) => m,
            Err(e) => return ipc_err(e.to_string()),
        };

        if let Some(override_size) = req.chunk_size {
            if override_size == 0 {
                return ipc_err("chunk_size must be greater than zero");
            }
            if override_size != manifest.chunk_size {
                manifest.chunk_size = override_size;
                if let Some(total_bytes) = manifest.total_file_size {
                    match ShareManifest::calculate_total_chunks(total_bytes, override_size) {
                        Ok(n) => manifest.total_chunks = Some(n),
                        Err(e) => return ipc_err(e.to_string()),
                    }
                }
            }
        }

        let staged_name = match manifest.staged_file_name.as_deref() {
            Some(n) => n,
            None => return ipc_err(format!("share session '{}' has no staged bundle", req.session_id)),
        };
        if staged_name.contains(['/', '\\', ':', '\0']) || staged_name == ".." {
            return ipc_err(format!("unsafe staged_file_name in manifest: '{staged_name}'"));
        }
        let bundle_path = session_dir.join(staged_name);

        let reader = match StagedBundleReader::open_from_path(&bundle_path, manifest) {
            Ok(r) => r,
            Err(e) => return ipc_err(e.to_string()),
        };

        let mut chunk_reader = ChunkReader::new(reader);
        match chunk_reader.read_chunk_at(req.chunk_index) {
            Ok(Some(chunk)) => ipc_ok(ShareReadChunkResponse {
                session_id: req.session_id,
                chunk_index: chunk.index,
                total_chunks: chunk.total_chunks,
                offset: chunk.offset,
                data_b64: B64.encode(&chunk.data),
                checksum: chunk.checksum,
                is_last: chunk.is_last,
            }),
            Ok(None) => ipc_err(format!("chunk_index {} out of range", req.chunk_index)),
            Err(e) => ipc_err(e.to_string()),
        }
    })
    .await
    .unwrap_or_else(|e| ipc_err(format!("task panicked: {e}")))
}

/// `share_receive_chunk` — verify SHA-256 and atomically write one received
/// chunk to `{session_dir}/parts/`. Out-of-order delivery is fully supported.
async fn share_receive_chunk(payload: Value) -> (bool, Value, Option<String>) {
    let req: ShareReceiveChunkRequest = match serde_json::from_value(payload) {
        Ok(r) => r,
        Err(e) => return ipc_err(format!("payload deserialise error: {e}")),
    };

    tokio::task::spawn_blocking(move || {
        let edms_root = resolve_edms_root(req.edms_root.as_deref());
        let mgr = ShareSessionManager::from_edms_root(&edms_root);
        let session_dir = match mgr.resolve_session_dir(&req.session_id) {
            Ok(d) => d,
            Err(e) => return ipc_err(e.to_string()),
        };
        let parts_dir = session_dir.join("parts");

        let data = match B64.decode(&req.data_b64) {
            Ok(b) => b,
            Err(e) => return ipc_err(format!("base64 decode error: {e}")),
        };

        let chunk = Chunk {
            index: req.chunk_index,
            total_chunks: req.total_chunks,
            offset: req.offset,
            data,
            checksum: req.checksum,
            is_last: req.is_last,
        };

        let assembler = ChunkAssembler::new(parts_dir, req.total_chunks);
        if let Err(e) = assembler.receive_chunk(&chunk) {
            return ipc_err(e.to_string());
        }

        let received_count = match assembler.received_count() {
            Ok(n) => n,
            Err(e) => return ipc_err(e.to_string()),
        };
        let is_complete = match assembler.is_complete() {
            Ok(b) => b,
            Err(e) => return ipc_err(e.to_string()),
        };

        ipc_ok(ShareReceiveChunkResponse {
            session_id: req.session_id,
            chunk_index: req.chunk_index,
            received_count,
            total_chunks: req.total_chunks,
            is_complete,
        })
    })
    .await
    .unwrap_or_else(|e| ipc_err(format!("task panicked: {e}")))
}

/// `share_reassemble` — reassemble all `total_chunks` parts into `bundle.zip`,
/// verify full-file SHA-256, audit ZIP entries, and move to `storage/imports/compressed/collections/`.
async fn share_reassemble(payload: Value) -> (bool, Value, Option<String>) {
    let req: ShareReassembleRequest = match serde_json::from_value(payload) {
        Ok(r) => r,
        Err(e) => return ipc_err(format!("payload deserialise error: {e}")),
    };

    tokio::task::spawn_blocking(move || {
        if let Err(e) = validate_collection_name(&req.collection_name) {
            return ipc_err(e.to_string());
        }
        let edms_root = resolve_edms_root(req.edms_root.as_deref());
        let mgr = ShareSessionManager::from_edms_root(&edms_root);
        let session_dir = match mgr.resolve_session_dir(&req.session_id) {
            Ok(d) => d,
            Err(e) => return ipc_err(e.to_string()),
        };
        let parts_dir = session_dir.join("parts");
        let bundle_path = session_dir.join("bundle.zip");

        let assembler = ChunkAssembler::new(parts_dir, req.total_chunks);
        let assembly = match assembler.reassemble(&bundle_path) {
            Ok(a) => a,
            Err(e) => return ipc_err(e.to_string()),
        };

        if !assembly.verify_against(&req.expected_checksum) {
            let _ = std::fs::remove_file(&bundle_path);
            return ipc_err(format!(
                "checksum mismatch: reassembled bundle checksum '{}' does not match expected '{}'",
                assembly.checksum, req.expected_checksum
            ));
        }

        let report = match audit_bundle_zip(&bundle_path, &req.expected_checksum) {
            Ok(r) => r,
            Err(e) => {
                let _ = std::fs::remove_file(&bundle_path);
                return ipc_err(e.to_string());
            }
        };

        let placed = match place_into_import(&bundle_path, &edms_root, &req.collection_name) {
            Ok(p) => p,
            Err(e) => return ipc_err(e.to_string()),
        };

        if req.cleanup_parts {
            let _ = assembler.cleanup_parts();
        }

        ipc_ok(ShareReassembleResponse {
            session_id: req.session_id,
            placed_path: placed.to_string_lossy().to_string(),
            computed_checksum: report.computed_checksum,
            file_size: report.file_size,
            entry_count: report.entry_count,
            has_manifest: report.has_manifest,
        })
    })
    .await
    .unwrap_or_else(|e| ipc_err(format!("task panicked: {e}")))
}

/// `share_transfer_state` — initialize, load, or atomically update `{session_dir}/transfer_state.json`.
async fn share_transfer_state(payload: Value) -> (bool, Value, Option<String>) {
    let req: ShareTransferStateRequest = match serde_json::from_value(payload) {
        Ok(r) => r,
        Err(e) => return ipc_err(format!("payload deserialise error: {e}")),
    };

    tokio::task::spawn_blocking(move || {
        let edms_root = resolve_edms_root(req.edms_root.as_deref());
        let mgr = ShareSessionManager::from_edms_root(&edms_root);
        let session_dir = match mgr.resolve_session_dir(&req.session_id) {
            Ok(d) => d,
            Err(e) => return ipc_err(e.to_string()),
        };
        if let Err(e) = std::fs::create_dir_all(&session_dir) {
            return ipc_err(e.to_string());
        }

        let store = TransferStore::new(&session_dir);
        let record_res = if !store.exists() {
            match req.init {
                Some(init) => {
                    let mut record = TransferRecord::new(
                        &req.session_id,
                        init.collection_name,
                        init.source_edms_id,
                        init.destination_edms_id,
                    );
                    if let Some(upd) = &req.update {
                        if let Err(e) = apply_transfer_update(&mut record, upd) {
                            return ipc_err(e.to_string());
                        }
                    }
                    store.save(&record).map(|()| record)
                }
                None => Err(ShareError::SessionNotFound(req.session_id.clone())),
            }
        } else if let Some(upd) = &req.update {
            store.update(|record| apply_transfer_update(record, upd))
        } else {
            store.load()
        };

        match record_res {
            Ok(record) => ipc_ok(ShareTransferStateResponse {
                transfer_id: record.transfer_id.to_string(),
                session_id: record.session_id,
                collection_name: record.collection_name,
                source_edms_id: record.source_edms_id,
                destination_edms_id: record.destination_edms_id,
                status: record.status,
                total_archive_size: record.total_archive_size,
                total_chunk_count: record.total_chunk_count,
                chunks_generated: record.chunks_generated,
                chunks_sent: record.chunks_sent,
                chunks_acknowledged: record.chunks_acknowledged,
                chunks_verified: record.chunks_verified,
                archive_checksum: record.archive_checksum,
                error_message: record.error_message,
                created_at: record.created_at,
                updated_at: record.updated_at,
                completed_at: record.completed_at,
            }),
            Err(e) => ipc_err(e.to_string()),
        }
    })
    .await
    .unwrap_or_else(|e| ipc_err(format!("task panicked: {e}")))
}

fn apply_transfer_update(
    record: &mut TransferRecord,
    upd: &TransferUpdatePayload,
) -> Result<(), ShareError> {
    if upd.add_chunks_generated > 0 {
        record.add_chunks_generated(upd.add_chunks_generated);
    }
    if upd.add_chunks_sent > 0 {
        record.add_chunks_sent(upd.add_chunks_sent);
    }
    if upd.add_chunks_acknowledged > 0 {
        record.add_chunks_acknowledged(upd.add_chunks_acknowledged);
    }
    if upd.add_chunks_verified > 0 {
        record.add_chunks_verified(upd.add_chunks_verified);
    }

    if let (Some(size), Some(checksum), Some(count)) = (
        upd.archive_size,
        upd.archive_checksum.as_deref(),
        upd.total_chunk_count,
    ) {
        record.set_archive_meta(size, checksum, count);
    }

    if let Some(reason) = &upd.fail_reason {
        record.fail(reason);
        return Ok(());
    }

    if let Some(status_str) = &upd.advance_to_status {
        let new_status = status_str
            .parse::<TransferStatus>()
            .map_err(ShareError::SourceInput)?;
        record.advance(new_status)?;
    }

    Ok(())
}

/// `share_resume_status` — report received and missing chunk indices on disk
/// so interrupted transfers can resume without re-sending already persisted chunks.
async fn share_resume_status(payload: Value) -> (bool, Value, Option<String>) {
    let req: ShareResumeStatusRequest = match serde_json::from_value(payload) {
        Ok(r) => r,
        Err(e) => return ipc_err(format!("payload deserialise error: {e}")),
    };

    tokio::task::spawn_blocking(move || {
        let edms_root = resolve_edms_root(req.edms_root.as_deref());
        let mgr = ShareSessionManager::from_edms_root(&edms_root);
        let session_dir = match mgr.resolve_session_dir(&req.session_id) {
            Ok(d) => d,
            Err(e) => return ipc_err(e.to_string()),
        };

        let parts_dir = session_dir.join("parts");
        let assembler = ChunkAssembler::new(parts_dir, req.total_chunks);
        let received_indices = match assembler.received_indices() {
            Ok(v) => v,
            Err(e) => return ipc_err(e.to_string()),
        };
        let missing_indices = match assembler.missing_indices() {
            Ok(v) => v,
            Err(e) => return ipc_err(e.to_string()),
        };
        let received_count = received_indices.len() as u32;
        let is_complete = missing_indices.is_empty() && received_count >= req.total_chunks;

        ipc_ok(ShareResumeStatusResponse {
            session_id: req.session_id,
            total_chunks: req.total_chunks,
            received_count,
            is_complete,
            received_indices,
            missing_indices,
        })
    })
    .await
    .unwrap_or_else(|e| ipc_err(format!("task panicked: {e}")))
}

/// `share_cleanup` — safely remove a targeted `share_{session_id}` workspace
/// and/or sweep expired sessions older than `max_age_secs`.
async fn share_cleanup(payload: Value) -> (bool, Value, Option<String>) {
    let req: ShareCleanupRequest = match serde_json::from_value(payload) {
        Ok(r) => r,
        Err(e) => return ipc_err(format!("payload deserialise error: {e}")),
    };

    if req.session_id.is_none() && req.max_age_secs.is_none() {
        return ipc_err("must supply session_id or max_age_secs");
    }

    tokio::task::spawn_blocking(move || {
        let edms_root = resolve_edms_root(req.edms_root.as_deref());
        let mgr = ShareSessionManager::from_edms_root(&edms_root);

        let session_removed = match &req.session_id {
            Some(sid) => match mgr.cleanup_session(sid) {
                Ok(removed) => removed,
                Err(e) => return ipc_err(e.to_string()),
            },
            None => false,
        };

        let expired_removed = match req.max_age_secs {
            Some(secs) => match mgr.cleanup_expired_sessions(secs) {
                Ok(ids) => ids,
                Err(e) => return ipc_err(e.to_string()),
            },
            None => Vec::new(),
        };

        ipc_ok(ShareCleanupResponse {
            session_removed,
            expired_removed,
        })
    })
    .await
    .unwrap_or_else(|e| ipc_err(format!("task panicked: {e}")))
}
