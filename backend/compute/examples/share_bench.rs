//! Head-to-head Rust benchmark comparing:
//!   1. Current Disk Chunked Infra (`16 KB` vs `64 KB` via ChunkReader + ChunkAssembler)
//!   2. Raw SHA-256 vs X25519 + HKDF-SHA256 + ChaCha20-Poly1305 AEAD throughput
//!   3. Real End-to-End Transfer on localhost:
//!        - Current `ChunkReader -> Base64 -> ChunkAssembler` (16 KB)
//!        - Advait's `QUIC (quinn)` Direct 64 KB Stream (TLS 1.3 + E2E X25519/ChaCha20-Poly1305)
//!        - Advait's `Encrypted WebSocket Relay (tokio-tungstenite)` 64 KB Fallback
//!   4. Connection handshake timing (QUIC vs TCP+WebSocket)
//!
//! Run in release mode for real numbers:
//!   cargo run --release --example share_bench

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use compute::share::chunker::{Chunk, ChunkAssembler, ChunkReader};
use compute::share::session::{
    DEFAULT_CANDIDATE_CHUNK_SIZE, SessionInitConfig, ShareManifest, ShareSessionManager,
    StagedBundleReader, compute_file_sha256_streaming,
};
use compute::share::transport_proto::{
    EphemeralQuicIdentity, PeerKeypair, STREAM_CHUNK_SIZE_64K, ShareE2eCipher,
    make_quic_client_endpoint, make_quic_server_endpoint, receive_bundle_quic,
    receive_bundle_ws_relay, send_bundle_quic, send_bundle_ws_relay, spawn_stateless_ws_relay,
};
use sha2::{Digest, Sha256};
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

fn bench_crypto_slicing(size_bytes: usize, frame_size: usize, with_aead: bool) -> (f64, f64) {
    let data = vec![0x5Au8; size_bytes];
    let alice = PeerKeypair::generate();
    let bob = PeerKeypair::generate();
    let cipher = ShareE2eCipher::derive(&alice, &bob.public, "crypto-bench").unwrap();

    let t0 = Instant::now();
    let mut seq = 0u64;
    let mut full_hasher = Sha256::new();
    for chunk in data.chunks(frame_size) {
        let _chunk_sha = Sha256::digest(chunk);
        if with_aead {
            let ct = cipher.seal(seq, chunk).unwrap();
            let pt = cipher.open(seq, &ct).unwrap();
            full_hasher.update(&pt);
        } else {
            full_hasher.update(chunk);
        }
        seq += 1;
    }
    let _digest = full_hasher.finalize();
    let secs = t0.elapsed().as_secs_f64();
    (secs * 1000.0, mb_per_sec(size_bytes, secs))
}

async fn bench_e2e_current_ipc_model(size_bytes: usize, src_bundle: &Path, sha: &str) -> (f64, f64) {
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

async fn bench_e2e_quic(
    size_bytes: usize,
    src_bundle: &Path,
    sha: &str,
    with_e2e_aead: bool,
) -> (f64, f64, f64) {
    let tmp = tempdir().unwrap();
    let srv_id = EphemeralQuicIdentity::generate().unwrap();
    let pinned = srv_id.cert_sha256;
    let (srv_ep, srv_addr) =
        make_quic_server_endpoint("127.0.0.1:0".parse().unwrap(), srv_id).unwrap();
    let cli_ep = make_quic_client_endpoint(pinned).unwrap();

    let manifest = ShareManifest {
        session_id: "quic-bench".into(),
        collection_name: "bench".into(),
        created_at: String::new(),
        updated_at: String::new(),
        status: compute::share::session::SessionStatus::Staged,
        total_file_size: Some(size_bytes as u64),
        chunk_size: STREAM_CHUNK_SIZE_64K,
        total_chunks: Some(
            ShareManifest::calculate_total_chunks(size_bytes as u64, STREAM_CHUNK_SIZE_64K)
                .unwrap(),
        ),
        file_checksum: Some(sha.to_string()),
        staged_file_name: Some("bundle.zip".into()),
    };

    let alice = PeerKeypair::generate();
    let bob = PeerKeypair::generate();
    let c_send = ShareE2eCipher::derive(&alice, &bob.public, "quic-bench").unwrap();
    let c_recv = ShareE2eCipher::derive(&bob, &alice.public, "quic-bench").unwrap();

    let t_hs = Instant::now();
    // Measure raw QUIC handshake once cleanly on loopback
    let hs_srv = tokio::spawn({
        let srv_ep = srv_ep.clone();
        async move {
            let inc = srv_ep.accept().await.unwrap();
            let _conn = inc.await.unwrap();
        }
    });
    let _hs_cli = cli_ep.connect(srv_addr, "localhost").unwrap().await.unwrap();
    let _ = hs_srv.await;
    let handshake_ms = t_hs.elapsed().as_secs_f64() * 1000.0;

    let out_zip = tmp.path().join("quic_recv.zip");
    let recv_task = tokio::spawn(async move {
        let cipher_ref = if with_e2e_aead { Some(&c_recv) } else { None };
        receive_bundle_quic(&srv_ep, &out_zip, cipher_ref).await.unwrap()
    });

    let t0 = Instant::now();
    let cipher_ref = if with_e2e_aead { Some(&c_send) } else { None };
    let send_res = send_bundle_quic(
        &cli_ep,
        srv_addr,
        src_bundle,
        manifest,
        STREAM_CHUNK_SIZE_64K,
        cipher_ref,
    )
    .await
    .unwrap();
    let recv_res = recv_task.await.unwrap();
    assert_eq!(send_res.sha256_hex, sha);
    assert_eq!(recv_res.sha256_hex, sha);

    let secs = t0.elapsed().as_secs_f64();
    (handshake_ms, secs * 1000.0, mb_per_sec(size_bytes, secs))
}

async fn bench_e2e_ws_relay(size_bytes: usize, src_bundle: &Path, sha: &str) -> (f64, f64) {
    let tmp = tempdir().unwrap();
    let (relay_addr, relay_handle) = spawn_stateless_ws_relay().await.unwrap();

    let manifest = ShareManifest {
        session_id: "ws-bench".into(),
        collection_name: "bench".into(),
        created_at: String::new(),
        updated_at: String::new(),
        status: compute::share::session::SessionStatus::Staged,
        total_file_size: Some(size_bytes as u64),
        chunk_size: STREAM_CHUNK_SIZE_64K,
        total_chunks: Some(
            ShareManifest::calculate_total_chunks(size_bytes as u64, STREAM_CHUNK_SIZE_64K)
                .unwrap(),
        ),
        file_checksum: Some(sha.to_string()),
        staged_file_name: Some("bundle.zip".into()),
    };

    let alice = PeerKeypair::generate();
    let bob = PeerKeypair::generate();
    let c_send = ShareE2eCipher::derive(&alice, &bob.public, "ws-bench").unwrap();
    let c_recv = ShareE2eCipher::derive(&bob, &alice.public, "ws-bench").unwrap();

    let out_zip = tmp.path().join("ws_recv.zip");
    let recv_task = tokio::spawn(async move {
        receive_bundle_ws_relay(relay_addr, &out_zip, &c_recv)
            .await
            .unwrap()
    });

    let t0 = Instant::now();
    let send_res = send_bundle_ws_relay(
        relay_addr,
        src_bundle,
        manifest,
        STREAM_CHUNK_SIZE_64K,
        &c_send,
    )
    .await
    .unwrap();
    let recv_res = recv_task.await.unwrap();
    let _ = relay_handle.await;

    assert_eq!(send_res.sha256_hex, sha);
    assert_eq!(recv_res.sha256_hex, sha);

    let secs = t0.elapsed().as_secs_f64();
    (secs * 1000.0, mb_per_sec(size_bytes, secs))
}

#[tokio::main]
async fn main() {
    // Ensure ShareSessionManager touches no workspace dir
    let _ = ShareSessionManager::new(std::env::temp_dir().join("edms_bench_unused"));
    let _ = SessionInitConfig::new("bench");

    println!("==========================================================================");
    println!(" EDMS Share Real Rust Benchmark: Chunked Disk Infra vs QUIC vs WS Relay   ");
    println!("==========================================================================\n");

    println!("1) Disk Chunk + Per-Chunk SHA-256 + Reassemble (16 KB vs 64 KB)");
    println!("--------------------------------------------------------------------------");
    for mb in [1usize, 10, 50] {
        let bytes = mb * 1024 * 1024;
        let (ms_16, tp_16) = bench_local_chunk_disk(bytes, 16 * 1024);
        let (ms_64, tp_64) = bench_local_chunk_disk(bytes, 64 * 1024);
        let speedup = ms_16 / ms_64.max(1e-6);
        println!(
            "  {:>2} MB | 16 KB parts: {:>7.2} ms ({:>6.1} MB/s) | 64 KB parts: {:>7.2} ms ({:>6.1} MB/s) | {:.2}x",
            mb, ms_16, tp_16, ms_64, tp_64, speedup
        );
    }

    println!("\n2) In-Memory Crypto Overhead (SHA-256 only vs X25519+ChaCha20-Poly1305+SHA-256)");
    println!("--------------------------------------------------------------------------");
    for mb in [10usize, 50] {
        let bytes = mb * 1024 * 1024;
        let (ms_sha, tp_sha) = bench_crypto_slicing(bytes, 64 * 1024, false);
        let (ms_e2e_64, tp_e2e_64) = bench_crypto_slicing(bytes, 64 * 1024, true);
        let (ms_e2e_16, tp_e2e_16) = bench_crypto_slicing(bytes, 16 * 1024, true);
        println!(
            "  {:>2} MB | SHA-256 (64K): {:>6.2} ms ({:>7.1} MB/s) | AEAD+SHA (64K): {:>6.2} ms ({:>7.1} MB/s) | AEAD+SHA (16K): {:>6.2} ms ({:>7.1} MB/s)",
            mb, ms_sha, tp_sha, ms_e2e_64, tp_e2e_64, ms_e2e_16, tp_e2e_16
        );
    }

    println!("\n3) End-to-End Local Transfer Comparison (Disk-to-Disk Verified SHA-256)");
    println!("--------------------------------------------------------------------------");
    let tmp = tempdir().unwrap();
    for mb in [1usize, 10, 50] {
        let bytes = mb * 1024 * 1024;
        let bundle = tmp.path().join(format!("bundle_{mb}mb.zip"));
        let sha = make_deterministic_file(&bundle, bytes);

        let (ms_ipc, tp_ipc) = bench_e2e_current_ipc_model(bytes, &bundle, &sha).await;
        let (ms_stream, tp_stream) = bench_local_chunk_stream(bytes, &bundle, &sha);
        let (hs_quic, ms_quic_tls, tp_quic_tls) = bench_e2e_quic(bytes, &bundle, &sha, false).await;
        let (_, ms_quic_e2e, tp_quic_e2e) = bench_e2e_quic(bytes, &bundle, &sha, true).await;
        let (ms_ws, tp_ws) = bench_e2e_ws_relay(bytes, &bundle, &sha).await;

        println!("  Payload: {} MB (QUIC loopback handshake: {:.2} ms)", mb, hs_quic);
        println!("    - Single-File 32KB IPC Model   : {:>8.2} ms ({:>7.1} MB/s)", ms_ipc, tp_ipc);
        println!("    - 32KB->64KB Stream (1 sync)   : {:>8.2} ms ({:>7.1} MB/s)", ms_stream, tp_stream);
        println!("    - QUIC 64KB (Native TLS 1.3)   : {:>8.2} ms ({:>7.1} MB/s)", ms_quic_tls, tp_quic_tls);
        println!("    - QUIC 64KB + X25519 E2E AEAD  : {:>8.2} ms ({:>7.1} MB/s)", ms_quic_e2e, tp_quic_e2e);
        println!("    - WS Relay 64KB + X25519 AEAD  : {:>8.2} ms ({:>7.1} MB/s)\n", ms_ws, tp_ws);
    }
}
