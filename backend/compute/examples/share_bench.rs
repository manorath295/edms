//! Production Share Benchmark comparing:
//!   1. `ChunkAssembler` per-chunk IPC assembly vs `ChunkStreamAssembler` (32 KiB -> 64 KiB BufWriter, 1 sync_all)
//!   2. Lightweight multi-threaded ZIP packaging modes (`DeflateDefault L6` vs `FastDeflateMt L1` vs `FastZstdMt L1` vs `Stored L0`)
//!
//! Run in release mode for real numbers:
//!   cargo run --release --example share_bench

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use compute::share::archive::{ZipCompressionMode, create_normalized_zip_with_mode};
use compute::share::chunker::{Chunk, ChunkAssembler, ChunkReader};
use compute::share::session::{
    DEFAULT_CANDIDATE_CHUNK_SIZE, SessionInitConfig, ShareManifest, ShareSessionManager,
    StagedBundleReader, compute_file_sha256_streaming,
};
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::time::Instant;
use tempfile::tempdir;

fn make_deterministic_file(path: &Path, size_bytes: usize) -> String {
    let mut f = File::create(path).unwrap();
    let mut block = vec![0u8; 64 * 1024];
    for (i, b) in block.iter_mut().enumerate() {
        *b = ((i * 31 + 7) % 251) as u8;
    }
    let mut rem = size_bytes;
    while rem > 0 {
        let n = rem.min(block.len());
        f.write_all(&block[..n]).unwrap();
        rem -= n;
    }
    f.flush().unwrap();
    let (_, sha) = compute_file_sha256_streaming(path).unwrap();
    sha
}

fn mb_per_sec(bytes: usize, secs: f64) -> f64 {
    (bytes as f64 / (1024.0 * 1024.0)) / secs.max(1e-9)
}

fn bench_local_chunk_disk(size_bytes: usize, chunk_size: usize) -> (f64, f64) {
    let tmp = tempdir().unwrap();
    let src_dir = tmp.path().join("src");
    let dst_dir = tmp.path().join("dst");
    fs::create_dir_all(&src_dir).unwrap();
    fs::create_dir_all(&dst_dir).unwrap();

    let src_bundle = src_dir.join("bundle.zip");
    let sha = make_deterministic_file(&src_bundle, size_bytes);
    let total_chunks = ShareManifest::calculate_total_chunks(size_bytes as u64, chunk_size).unwrap();

    let manifest = ShareManifest {
        session_id: "bench-sess".into(),
        collection_name: "bench".into(),
        created_at: String::new(),
        updated_at: String::new(),
        status: compute::share::session::SessionStatus::Staged,
        total_file_size: Some(size_bytes as u64),
        chunk_size,
        total_chunks: Some(total_chunks),
        file_checksum: Some(sha.clone()),
        staged_file_name: Some("bundle.zip".into()),
    };

    let t0 = Instant::now();
    let reader = StagedBundleReader::open_from_path(&src_bundle, manifest).unwrap();
    let mut cr = ChunkReader::new(reader);
    let assembler = ChunkAssembler::new(dst_dir.join("parts"), total_chunks);

    while let Some(chunk) = cr.read_next_chunk().unwrap() {
        assembler.receive_chunk(&chunk).unwrap();
    }
    let res = assembler.reassemble(&dst_dir.join("rebuilt.zip")).unwrap();
    assert!(res.verify_against(&sha));

    let secs = t0.elapsed().as_secs_f64();
    (secs * 1000.0, mb_per_sec(size_bytes, secs))
}

fn bench_local_chunk_stream(size_bytes: usize, src_bundle: &Path, sha: &str) -> (f64, f64) {
    let tmp = tempdir().unwrap();
    let dst_dir = tmp.path().join("dst");
    fs::create_dir_all(&dst_dir).unwrap();
    let total_chunks =
        ShareManifest::calculate_total_chunks(size_bytes as u64, DEFAULT_CANDIDATE_CHUNK_SIZE)
            .unwrap();

    let manifest = ShareManifest {
        session_id: "stream-sess".into(),
        collection_name: "bench".into(),
        created_at: String::new(),
        updated_at: String::new(),
        status: compute::share::session::SessionStatus::Staged,
        total_file_size: Some(size_bytes as u64),
        chunk_size: DEFAULT_CANDIDATE_CHUNK_SIZE,
        total_chunks: Some(total_chunks),
        file_checksum: Some(sha.to_string()),
        staged_file_name: Some("bundle.zip".into()),
    };

    let t0 = Instant::now();
    let reader = StagedBundleReader::open_from_path(src_bundle, manifest).unwrap();
    let mut cr = ChunkReader::new(reader);
    let assembler = ChunkAssembler::new(dst_dir.join("parts"), total_chunks);
    let mut stream = assembler.open_stream(dst_dir.join("streamed.zip")).unwrap();

    while let Some(chunk) = cr.read_next_chunk().unwrap() {
        stream.push_chunk(&chunk).unwrap();
    }
    let res = stream.finish().unwrap();
    assert!(res.verify_against(sha));

    let secs = t0.elapsed().as_secs_f64();
    (secs * 1000.0, mb_per_sec(size_bytes, secs))
}

fn bench_e2e_ipc_model(size_bytes: usize, src_bundle: &Path, sha: &str) -> (f64, f64) {
    let tmp = tempdir().unwrap();
    let total_chunks =
        ShareManifest::calculate_total_chunks(size_bytes as u64, DEFAULT_CANDIDATE_CHUNK_SIZE)
            .unwrap();
    let manifest = ShareManifest {
        session_id: "ipc-model".into(),
        collection_name: "bench".into(),
        created_at: String::new(),
        updated_at: String::new(),
        status: compute::share::session::SessionStatus::Staged,
        total_file_size: Some(size_bytes as u64),
        chunk_size: DEFAULT_CANDIDATE_CHUNK_SIZE,
        total_chunks: Some(total_chunks),
        file_checksum: Some(sha.to_string()),
        staged_file_name: Some("bundle.zip".into()),
    };

    let t0 = Instant::now();
    let reader = StagedBundleReader::open_from_path(src_bundle, manifest).unwrap();
    let mut cr = ChunkReader::new(reader);
    let assembler = ChunkAssembler::new(tmp.path().join("parts"), total_chunks);

    // Simulates Base64 JSON envelope overhead used by `share_read_chunk` -> `share_receive_chunk`
    while let Some(chunk) = cr.read_next_chunk().unwrap() {
        let b64 = B64.encode(&chunk.data);
        let decoded = B64.decode(&b64).unwrap();
        let rx_chunk = Chunk {
            index: chunk.index,
            total_chunks: chunk.total_chunks,
            offset: chunk.offset,
            data: decoded,
            checksum: chunk.checksum,
            is_last: chunk.is_last,
        };
        assembler.receive_chunk(&rx_chunk).unwrap();
    }
    let res = assembler.reassemble(&tmp.path().join("rebuilt.zip")).unwrap();
    assert!(res.verify_against(sha));

    let secs = t0.elapsed().as_secs_f64();
    (secs * 1000.0, mb_per_sec(size_bytes, secs))
}

fn main() {
    let _ = ShareSessionManager::new(std::env::temp_dir().join("edms_bench_unused"));
    let _ = SessionInitConfig::new("bench");

    println!("==========================================================================");
    println!(" EDMS Share Production Benchmark: Buffered Stream vs IPC + Fast ZIP       ");
    println!("==========================================================================\n");

    println!("1) Disk Chunk Assembler (`receive_chunk` 32 KiB vs 64 KiB)");
    println!("--------------------------------------------------------------------------");
    for mb in [1usize, 10] {
        let bytes = mb * 1024 * 1024;
        let (ms_32, tp_32) = bench_local_chunk_disk(bytes, 32 * 1024);
        let (ms_64, tp_64) = bench_local_chunk_disk(bytes, 64 * 1024);
        println!(
            "  {:>2} MB | 32 KB IPC: {:>7.2} ms ({:>5.1} MB/s) | 64 KB IPC: {:>7.2} ms ({:>5.1} MB/s)",
            mb, ms_32, tp_32, ms_64, tp_64
        );
    }

    println!("\n2) Disk-to-Disk Assembly Comparison (`ChunkAssembler` vs `ChunkStreamAssembler`)");
    println!("--------------------------------------------------------------------------");
    let tmp = tempdir().unwrap();
    for mb in [1usize, 10, 50] {
        let bytes = mb * 1024 * 1024;
        let bundle = tmp.path().join(format!("bundle_{mb}mb.zip"));
        let sha = make_deterministic_file(&bundle, bytes);

        let (ms_ipc, tp_ipc) = bench_e2e_ipc_model(bytes, &bundle, &sha);
        let (ms_stream, tp_stream) = bench_local_chunk_stream(bytes, &bundle, &sha);

        println!("  Payload: {} MB", mb);
        println!("    - Single-File 32KB IPC Model   : {:>8.2} ms ({:>7.1} MB/s)", ms_ipc, tp_ipc);
        println!("    - 32KB->64KB Stream (1 sync)   : {:>8.2} ms ({:>7.1} MB/s)\n", ms_stream, tp_stream);
    }

    println!("3) ZIP Packaging Benchmark on 1,500 EQP JSON Files (Compress + Decompress)");
    println!("--------------------------------------------------------------------------");
    let eqp_root = tmp.path().join("eqp_sample");
    let mut raw_total_bytes = 0u64;
    for i in 0..500 {
        let d = eqp_root.join("globalEQPData").join(format!("E{i:04}-AAA"));
        fs::create_dir_all(&d).unwrap();
        let req = format!(
            "{{\"eid\":\"E{i:04}-AAA\",\"method\":\"POST\",\"endpoint\":\"https://api.example.com/v1/orders/{i}\",\"headers\":{{\"Content-Type\":\"application/json\",\"Authorization\":\"Bearer sample_token_payload\"}},\"body\":\"{}\"}}",
            "json_key_value_pattern_".repeat(120)
        );
        let resp = format!(
            "{{\"status\":200,\"ok\":true,\"items\":[{{\"id\":{i},\"data\":\"{}\"}}]}}",
            "response_payload_record_".repeat(120)
        );
        let hdr = "{\"Content-Type\":\"application/json\",\"Cache-Control\":\"no-store\"}";
        raw_total_bytes += (req.len() + resp.len() + hdr.len()) as u64;
        fs::write(d.join("qp1_request.json"), req).unwrap();
        fs::write(d.join("qp1_response.json"), resp).unwrap();
        fs::write(d.join("qp1_headers.json"), hdr).unwrap();
    }
    fs::write(eqp_root.join("repoview-manifest.json"), b"{}").unwrap();
    println!(
        "  Raw EQP payload: {:.2} MB across 1,501 files",
        raw_total_bytes as f64 / (1024.0 * 1024.0)
    );
    for (label, mode) in [
        ("Deflate L6 (old 1T)", ZipCompressionMode::DeflateDefault),
        ("Deflate L1 (fast 1T)", ZipCompressionMode::FastDeflateSingle),
        ("Deflate L1 (MT)", ZipCompressionMode::FastDeflateMt),
        ("Zstd L1 (MT)", ZipCompressionMode::FastZstdMt),
        ("Stored L0 (no comp)", ZipCompressionMode::Stored),
    ] {
        let out = tmp.path().join(format!("pkg_{mode:?}.zip"));
        let t_comp = Instant::now();
        let (zip_bytes, _) = create_normalized_zip_with_mode(&eqp_root, &out, mode).unwrap();
        let comp_ms = t_comp.elapsed().as_secs_f64() * 1000.0;

        let t_decomp = Instant::now();
        let mut ar = zip::ZipArchive::new(File::open(&out).unwrap()).unwrap();
        let mut buf = Vec::with_capacity(8192);
        for idx in 0..ar.len() {
            buf.clear();
            let mut f = ar.by_index(idx).unwrap();
            std::io::Read::read_to_end(&mut f, &mut buf).unwrap();
        }
        let decomp_ms = t_decomp.elapsed().as_secs_f64() * 1000.0;

        println!(
            "    - {:<21} | Compress: {:>6.1} ms | Decompress: {:>6.1} ms | Size: {:>5.2} MB",
            label,
            comp_ms,
            decomp_ms,
            zip_bytes as f64 / (1024.0 * 1024.0)
        );
    }
}
