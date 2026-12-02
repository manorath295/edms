//! Prototype transport & E2E crypto layer for EDMS Share benchmarking.
//!
//! Plugs directly onto existing local infra (`StagedBundleReader`, `ShareSessionManager`,
//! `archive::audit_bundle_zip`, `archive::place_into_import`) to compare:
//! 1. **STUN (RFC 8489)** minimal public IP:Port discovery packet codec.
//! 2. **QUIC (`quinn`)** primary transport over UDP with TLS 1.3 + peer cert pinning.
//! 3. **E2E Encrypted WebSocket Relay (`tokio-tungstenite`)** fallback over TCP.
//! 4. **Zero-Knowledge Session Crypto (`X25519` + `HKDF-SHA256` + `ChaCha20-Poly1305`)**
//!    with 64-bit monotonic sequence numbers bound into AEAD AAD.

use crate::share::archive::{audit_bundle_zip, place_into_import};
use crate::share::session::{ShareError, ShareManifest, StagedBundleReader};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use futures_util::{SinkExt, StreamExt};
use hkdf::Hkdf;
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rand_core::OsRng;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{BufWriter, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tempfile::NamedTempFile;
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio_tungstenite::{accept_async, connect_async, tungstenite::Message};
use x25519_dalek::{PublicKey, StaticSecret};

/// Recommended streaming chunk size from Advait's transport analysis (64 KiB).
pub const STREAM_CHUNK_SIZE_64K: usize = 64 * 1024;
const QUIC_ALPN: &[u8] = b"edms-share/1";
const HKDF_INFO: &[u8] = b"edms-share-e2e-v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveTransport {
    QuicDirect,
    EncryptedWsRelay,
}

#[derive(Debug, Clone)]
pub struct TransferMetrics {
    pub transport: ActiveTransport,
    pub bytes_transferred: u64,
    pub sha256_hex: String,
    pub frames_sent: u64,
}

// ── 1. Zero-Knowledge E2E Crypto (X25519 + HKDF-SHA256 + ChaCha20-Poly1305) ──

/// Ephemeral X25519 keypair generated locally on sender or receiver.
pub struct PeerKeypair {
    secret: StaticSecret,
    pub public: [u8; 32],
}

impl PeerKeypair {
    pub fn generate() -> Self {
        let secret = StaticSecret::random_from_rng(OsRng);
        let public = *PublicKey::from(&secret).as_bytes();
        Self { secret, public }
    }
}

/// Authenticated AEAD cipher bound to `(X25519 SharedSecret, session_id)` with
/// monotonic 64-bit sequence numbers in both nonce and AAD.
pub struct ShareE2eCipher {
    cipher: ChaCha20Poly1305,
}

impl ShareE2eCipher {
    pub fn derive(own: &PeerKeypair, peer_pub: &[u8; 32], session_id: &str) -> Result<Self, ShareError> {
        let peer_pk = PublicKey::from(*peer_pub);
        let shared = own.secret.diffie_hellman(&peer_pk);

        let hk = Hkdf::<Sha256>::new(Some(session_id.as_bytes()), shared.as_bytes());
        let mut key = [0u8; 32];
        hk.expand(HKDF_INFO, &mut key)
            .map_err(|e| ShareError::SourceInput(format!("hkdf expand failed: {e}")))?;

        let cipher = ChaCha20Poly1305::new_from_slice(&key)
            .map_err(|e| ShareError::SourceInput(format!("aead init failed: {e}")))?;
        Ok(Self { cipher })
    }

    pub fn seal(&self, seq: u64, plaintext: &[u8]) -> Result<Vec<u8>, ShareError> {
        let nonce_bytes = seq_nonce(seq);
        let aad = seq.to_be_bytes();
        self.cipher
            .encrypt(
                &Nonce::from(nonce_bytes),
                Payload {
                    msg: plaintext,
                    aad: &aad,
                },
            )
            .map_err(|e| ShareError::SourceInput(format!("encrypt failed: {e}")))
    }

    pub fn open(&self, seq: u64, ciphertext: &[u8]) -> Result<Vec<u8>, ShareError> {
        let nonce_bytes = seq_nonce(seq);
        let aad = seq.to_be_bytes();
        self.cipher
            .decrypt(
                &Nonce::from(nonce_bytes),
                Payload {
                    msg: ciphertext,
                    aad: &aad,
                },
            )
            .map_err(|_| {
                ShareError::ChecksumMismatch {
                    expected: format!("valid AEAD tag for seq {seq}"),
                    actual: "decrypt/auth failed".to_string(),
                    context: "e2e frame".to_string(),
                }
            })
    }
}

fn seq_nonce(seq: u64) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[4..12].copy_from_slice(&seq.to_be_bytes());
    nonce
}

// ── 2. Minimal RFC 8489 STUN Binding Request / XOR-MAPPED-ADDRESS ───────────

const STUN_BINDING_REQUEST: u16 = 0x0001;
const STUN_BINDING_RESPONSE: u16 = 0x0101;
const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;

/// Builds a stateless 20-byte RFC 8489 STUN Binding Request.
pub fn build_stun_binding_request(tx_id: [u8; 12]) -> [u8; 20] {
    let mut pkt = [0u8; 20];
    pkt[0..2].copy_from_slice(&STUN_BINDING_REQUEST.to_be_bytes());
    pkt[2..4].copy_from_slice(&0u16.to_be_bytes()); // message length = 0
    pkt[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    pkt[8..20].copy_from_slice(&tx_id);
    pkt
}

/// Encodes an RFC 8489 IPv4 Binding Success Response (for local mock/testing).
pub fn build_stun_binding_response(tx_id: [u8; 12], mapped: SocketAddr) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(32);
    pkt.extend_from_slice(&STUN_BINDING_RESPONSE.to_be_bytes());
    pkt.extend_from_slice(&12u16.to_be_bytes()); // attribute header (4) + ipv4 xor-mapped (8)
    pkt.extend_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    pkt.extend_from_slice(&tx_id);

    pkt.extend_from_slice(&ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
    pkt.extend_from_slice(&8u16.to_be_bytes());
    pkt.push(0); // reserved
    pkt.push(0x01); // IPv4 family

    let xport = mapped.port() ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
    pkt.extend_from_slice(&xport.to_be_bytes());

    let ip_u32 = match mapped.ip() {
        IpAddr::V4(v4) => u32::from(v4),
        IpAddr::V6(_) => u32::from(Ipv4Addr::LOCALHOST),
    };
    pkt.extend_from_slice(&(ip_u32 ^ STUN_MAGIC_COOKIE).to_be_bytes());
    pkt
}

/// Parses an RFC 8489 STUN Binding Response carrying `XOR-MAPPED-ADDRESS` (IPv4).
pub fn parse_stun_binding_response(pkt: &[u8], expected_tx: &[u8; 12]) -> Result<SocketAddr, ShareError> {
    if pkt.len() < 20 {
        return Err(ShareError::SourceInput("stun packet shorter than 20 bytes".into()));
    }
    let msg_type = u16::from_be_bytes([pkt[0], pkt[1]]);
    let msg_len = u16::from_be_bytes([pkt[2], pkt[3]]) as usize;
    let cookie = u32::from_be_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]);
    if msg_type != STUN_BINDING_RESPONSE || cookie != STUN_MAGIC_COOKIE || &pkt[8..20] != expected_tx {
        return Err(ShareError::SourceInput("invalid stun response header or tx_id".into()));
    }
    if pkt.len() < 20 + msg_len {
        return Err(ShareError::SourceInput("truncated stun payload".into()));
    }

    let mut pos = 20;
    let end = 20 + msg_len;
    while pos + 4 <= end {
        let attr_type = u16::from_be_bytes([pkt[pos], pkt[pos + 1]]);
        let attr_len = u16::from_be_bytes([pkt[pos + 2], pkt[pos + 3]]) as usize;
        pos += 4;
        if pos + attr_len > end {
            break;
        }
        if attr_type == ATTR_XOR_MAPPED_ADDRESS && attr_len >= 8 && pkt[pos + 1] == 0x01 {
            let xport = u16::from_be_bytes([pkt[pos + 2], pkt[pos + 3]]);
            let port = xport ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
            let xip = u32::from_be_bytes([pkt[pos + 4], pkt[pos + 5], pkt[pos + 6], pkt[pos + 7]]);
            let ip = Ipv4Addr::from(xip ^ STUN_MAGIC_COOKIE);
            return Ok(SocketAddr::new(IpAddr::V4(ip), port));
        }
        // Attributes are padded to 4-byte boundaries
        let padded = (attr_len + 3) & !3;
        pos += padded;
    }

    Err(ShareError::SourceInput("stun response missing XOR-MAPPED-ADDRESS".into()))
}

/// Discovers external mapped socket address by querying a STUN server over UDP.
pub async fn stun_discover_addr(
    local_sock: &UdpSocket,
    stun_server: SocketAddr,
    timeout_dur: Duration,
) -> Result<SocketAddr, ShareError> {
    let mut tx_id = [0u8; 12];
    rand_core::RngCore::fill_bytes(&mut OsRng, &mut tx_id);
    let req = build_stun_binding_request(tx_id);

    local_sock.send_to(&req, stun_server).await?;
    let mut buf = [0u8; 512];
    let (n, _) = tokio::time::timeout(timeout_dur, local_sock.recv_from(&mut buf))
        .await
        .map_err(|_| ShareError::SourceInput("stun discovery timed out".into()))??;

    parse_stun_binding_response(&buf[..n], &tx_id)
}

// ── 3. QUIC Ephemeral Cert + SHA-256 Fingerprint Verifier ────────────────────

pub struct EphemeralQuicIdentity {
    pub cert_der: CertificateDer<'static>,
    pub key_der: PrivateKeyDer<'static>,
    pub cert_sha256: [u8; 32],
}

impl EphemeralQuicIdentity {
    pub fn generate() -> Result<Self, ShareError> {
        let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
            .map_err(|e| ShareError::SourceInput(format!("rcgen failed: {e}")))?;
        let cert_der = CertificateDer::from(ck.cert.der().to_vec());
        let cert_sha256: [u8; 32] = Sha256::digest(cert_der.as_ref()).into();
        let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(ck.key_pair.serialize_der()));
        Ok(Self {
            cert_der,
            key_der,
            cert_sha256,
        })
    }
}

#[derive(Debug)]
struct PinnedCertVerifier {
    expected_sha256: [u8; 32],
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ServerCertVerifier for PinnedCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let actual: [u8; 32] = Sha256::digest(end_entity.as_ref()).into();
        if actual == self.expected_sha256 {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("pinned peer certificate sha256 mismatch".into()))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

pub fn make_quic_server_endpoint(
    bind_addr: SocketAddr,
    id: EphemeralQuicIdentity,
) -> Result<(quinn::Endpoint, SocketAddr), ShareError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| ShareError::SourceInput(format!("rustls versions: {e}")))?
        .with_no_client_auth()
        .with_single_cert(vec![id.cert_der], id.key_der)
        .map_err(|e| ShareError::SourceInput(format!("rustls cert: {e}")))?;
    tls.alpn_protocols = vec![QUIC_ALPN.to_vec()];

    let quic_crypto = QuicServerConfig::try_from(tls)
        .map_err(|e| ShareError::SourceInput(format!("quinn server crypto: {e}")))?;
    let server_cfg = quinn::ServerConfig::with_crypto(Arc::new(quic_crypto));

    let endpoint = quinn::Endpoint::server(server_cfg, bind_addr)?;
    let addr = endpoint.local_addr()?;
    Ok((endpoint, addr))
}

pub fn make_quic_client_endpoint(expected_cert_sha256: [u8; 32]) -> Result<quinn::Endpoint, ShareError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = Arc::new(PinnedCertVerifier {
        expected_sha256: expected_cert_sha256,
        provider: provider.clone(),
    });

    let mut tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| ShareError::SourceInput(format!("rustls client versions: {e}")))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    tls.alpn_protocols = vec![QUIC_ALPN.to_vec()];

    let quic_crypto = QuicClientConfig::try_from(tls)
        .map_err(|e| ShareError::SourceInput(format!("quinn client crypto: {e}")))?;
    let client_cfg = quinn::ClientConfig::new(Arc::new(quic_crypto));

    let mut endpoint = quinn::Endpoint::client(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0))?;
    endpoint.set_default_client_config(client_cfg);
    Ok(endpoint)
}

// ── 4. QUIC Streaming Send / Receive (using StagedBundleReader + E2E Cipher) ──

/// Sends a staged bundle over a QUIC stream (`chunk_size` configurable, e.g. 64 KiB).
///
/// Frame wire format on QUIC stream: `[u32_be frame_len][ciphertext]`.
/// Passing `cipher = Some(...)` adds zero-knowledge X25519+ChaCha20-Poly1305 on top of QUIC TLS 1.3;
/// passing `None` streams plaintext directly over QUIC TLS 1.3 (useful to benchmark raw vs E2E).
pub async fn send_bundle_quic(
    client: &quinn::Endpoint,
    peer_addr: SocketAddr,
    bundle_path: &Path,
    mut manifest: ShareManifest,
    chunk_size: usize,
    cipher: Option<&ShareE2eCipher>,
) -> Result<TransferMetrics, ShareError> {
    manifest.chunk_size = chunk_size;
    if let Some(sz) = manifest.total_file_size {
        manifest.total_chunks = Some(ShareManifest::calculate_total_chunks(sz, chunk_size)?);
    }

    let connecting = client
        .connect(peer_addr, "localhost")
        .map_err(|e| ShareError::SourceInput(format!("quic connect err: {e}")))?;
    let conn = connecting
        .await
        .map_err(|e| ShareError::SourceInput(format!("quic handshake err: {e}")))?;

    let mut send = conn
        .open_uni()
        .await
        .map_err(|e| ShareError::SourceInput(format!("quic open_uni err: {e}")))?;

    let mut reader = StagedBundleReader::open_from_path(bundle_path, manifest.clone())?;
    let mut seq = 0u64;
    let mut total_bytes = 0u64;

    while let Some(slice) = reader.read_next_slice()? {
        total_bytes += slice.data.len() as u64;
        if let Some(c) = cipher {
            let ct = c.seal(seq, &slice.data)?;
            let len = (ct.len() as u32).to_be_bytes();
            send.write_all(&len)
                .await
                .map_err(|e| ShareError::SourceInput(format!("quic write err: {e}")))?;
            send.write_all(&ct)
                .await
                .map_err(|e| ShareError::SourceInput(format!("quic write err: {e}")))?;
        } else {
            let len = (slice.data.len() as u32).to_be_bytes();
            send.write_all(&len)
                .await
                .map_err(|e| ShareError::SourceInput(format!("quic write err: {e}")))?;
            send.write_all(&slice.data)
                .await
                .map_err(|e| ShareError::SourceInput(format!("quic write err: {e}")))?;
        }
        seq += 1;
    }

    send.finish()
        .map_err(|e| ShareError::SourceInput(format!("quic finish err: {e}")))?;
    let _ = send.stopped().await;

    Ok(TransferMetrics {
        transport: ActiveTransport::QuicDirect,
        bytes_transferred: total_bytes,
        sha256_hex: manifest.file_checksum.unwrap_or_default(),
        frames_sent: seq,
    })
}

/// Receives one staged bundle over a QUIC stream, writing atomically to `output_path`
/// and computing SHA-256 on the fly.
pub async fn receive_bundle_quic(
    server: &quinn::Endpoint,
    output_path: &Path,
    cipher: Option<&ShareE2eCipher>,
) -> Result<TransferMetrics, ShareError> {
    let incoming = server
        .accept()
        .await
        .ok_or_else(|| ShareError::SourceInput("quic server closed before accept".into()))?;
    let conn = incoming
        .await
        .map_err(|e| ShareError::SourceInput(format!("quic incoming handshake err: {e}")))?;
    let mut recv = conn
        .accept_uni()
        .await
        .map_err(|e| ShareError::SourceInput(format!("quic accept_uni err: {e}")))?;

    let parent = output_path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let tmp = NamedTempFile::new_in(parent)?;
    let mut writer = BufWriter::with_capacity(STREAM_CHUNK_SIZE_64K, tmp.as_file());
    let mut hasher = Sha256::new();

    let mut seq = 0u64;
    let mut total_bytes = 0u64;
    let mut len_buf = [0u8; 4];

    loop {
        match recv.read_exact(&mut len_buf).await {
            Ok(()) => {}
            Err(quinn::ReadExactError::FinishedEarly(0)) => break,
            Err(e) => return Err(ShareError::SourceInput(format!("quic frame hdr err: {e}"))),
        }
        let frame_len = u32::from_be_bytes(len_buf) as usize;
        let mut frame = vec![0u8; frame_len];
        recv.read_exact(&mut frame)
            .await
            .map_err(|e| ShareError::SourceInput(format!("quic frame body err: {e}")))?;

        let plain = match cipher {
            Some(c) => c.open(seq, &frame)?,
            None => frame,
        };
        writer.write_all(&plain)?;
        hasher.update(&plain);
        total_bytes += plain.len() as u64;
        seq += 1;
    }

    writer.flush()?;
    drop(writer);
    tmp.as_file().sync_all()?;
    tmp.persist(output_path)
        .map_err(|e| ShareError::Persist(e.to_string()))?;

    Ok(TransferMetrics {
        transport: ActiveTransport::QuicDirect,
        bytes_transferred: total_bytes,
        sha256_hex: hex::encode(hasher.finalize()),
        frames_sent: seq,
    })
}

// ── 5. E2E Encrypted WebSocket Relay Fallback (`tokio-tungstenite`) ─────────

/// Stateless two-client WebSocket relay proxy: binds on loopback and forwards raw
/// binary frames blindly between the first peer (sender) and second peer (receiver).
/// Demonstrates that Cloud relay sees ciphertext only and cannot read payloads.
pub async fn spawn_stateless_ws_relay() -> Result<(SocketAddr, tokio::task::JoinHandle<Result<(), ShareError>>), ShareError> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;

    let handle = tokio::spawn(async move {
        let (s1, _) = listener.accept().await?;
        let (s2, _) = listener.accept().await?;

        let ws1 = accept_async(s1)
            .await
            .map_err(|e| ShareError::SourceInput(format!("relay ws1 err: {e}")))?;
        let ws2 = accept_async(s2)
            .await
            .map_err(|e| ShareError::SourceInput(format!("relay ws2 err: {e}")))?;

        let (mut tx1, mut rx1) = ws1.split();
        let (mut tx2, mut rx2) = ws2.split();

        let f1 = async {
            while let Some(msg) = rx1.next().await {
                let msg = msg.map_err(|e| ShareError::SourceInput(e.to_string()))?;
                let is_close = msg.is_close();
                tx2.send(msg)
                    .await
                    .map_err(|e| ShareError::SourceInput(e.to_string()))?;
                if is_close {
                    break;
                }
            }
            Ok::<_, ShareError>(())
        };

        let f2 = async {
            while let Some(msg) = rx2.next().await {
                let msg = msg.map_err(|e| ShareError::SourceInput(e.to_string()))?;
                let is_close = msg.is_close();
                tx1.send(msg)
                    .await
                    .map_err(|e| ShareError::SourceInput(e.to_string()))?;
                if is_close {
                    break;
                }
            }
            Ok::<_, ShareError>(())
        };

        let _ = tokio::join!(f1, f2);
        Ok(())
    });

    Ok((addr, handle))
}

pub async fn send_bundle_ws_relay(
    relay_addr: SocketAddr,
    bundle_path: &Path,
    mut manifest: ShareManifest,
    chunk_size: usize,
    cipher: &ShareE2eCipher,
) -> Result<TransferMetrics, ShareError> {
    manifest.chunk_size = chunk_size;
    if let Some(sz) = manifest.total_file_size {
        manifest.total_chunks = Some(ShareManifest::calculate_total_chunks(sz, chunk_size)?);
    }

    let url = format!("ws://{relay_addr}");
    let (mut ws, _) = connect_async(&url)
        .await
        .map_err(|e| ShareError::SourceInput(format!("ws sender connect err: {e}")))?;

    let mut reader = StagedBundleReader::open_from_path(bundle_path, manifest.clone())?;
    let mut seq = 0u64;
    let mut total_bytes = 0u64;

    while let Some(slice) = reader.read_next_slice()? {
        total_bytes += slice.data.len() as u64;
        let ct = cipher.seal(seq, &slice.data)?;
        ws.send(Message::Binary(ct.into()))
            .await
            .map_err(|e| ShareError::SourceInput(format!("ws send err: {e}")))?;
        seq += 1;
    }

    // Empty binary frame marks explicit E2E EOF before WS Close.
    ws.send(Message::Binary(Vec::new().into()))
        .await
        .map_err(|e| ShareError::SourceInput(format!("ws eof send err: {e}")))?;
    let _ = ws.close(None).await;

    Ok(TransferMetrics {
        transport: ActiveTransport::EncryptedWsRelay,
        bytes_transferred: total_bytes,
        sha256_hex: manifest.file_checksum.unwrap_or_default(),
        frames_sent: seq,
    })
}

pub async fn receive_bundle_ws_relay(
    relay_addr: SocketAddr,
    output_path: &Path,
    cipher: &ShareE2eCipher,
) -> Result<TransferMetrics, ShareError> {
    let url = format!("ws://{relay_addr}");
    let (mut ws, _) = connect_async(&url)
        .await
        .map_err(|e| ShareError::SourceInput(format!("ws recv connect err: {e}")))?;

    let parent = output_path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let tmp = NamedTempFile::new_in(parent)?;
    let mut writer = BufWriter::with_capacity(STREAM_CHUNK_SIZE_64K, tmp.as_file());
    let mut hasher = Sha256::new();

    let mut seq = 0u64;
    let mut total_bytes = 0u64;

    while let Some(msg) = ws.next().await {
        let msg = msg.map_err(|e| ShareError::SourceInput(format!("ws recv err: {e}")))?;
        match msg {
            Message::Binary(data) => {
                if data.is_empty() {
                    break;
                }
                let plain = cipher.open(seq, data.as_ref())?;
                writer.write_all(&plain)?;
                hasher.update(&plain);
                total_bytes += plain.len() as u64;
                seq += 1;
            }
            Message::Close(_) => break,
            _ => {}
        }
    }

    writer.flush()?;
    drop(writer);
    tmp.as_file().sync_all()?;
    tmp.persist(output_path)
        .map_err(|e| ShareError::Persist(e.to_string()))?;

    Ok(TransferMetrics {
        transport: ActiveTransport::EncryptedWsRelay,
        bytes_transferred: total_bytes,
        sha256_hex: hex::encode(hasher.finalize()),
        frames_sent: seq,
    })
}

// ── 6. QUIC -> Encrypted WS Automatic Fallback Orchestrator ──────────────────

/// Attempts direct QUIC connection with `quic_timeout` (e.g. 3 seconds in production);
/// automatically falls back to the E2E encrypted WebSocket relay if UDP/QUIC fails or times out.
pub async fn send_bundle_quic_or_ws_fallback(
    quic_client: &quinn::Endpoint,
    quic_peer: SocketAddr,
    quic_timeout: Duration,
    ws_relay: SocketAddr,
    bundle_path: &Path,
    manifest: ShareManifest,
    chunk_size: usize,
    cipher: &ShareE2eCipher,
) -> Result<TransferMetrics, ShareError> {
    let quic_attempt = tokio::time::timeout(
        quic_timeout,
        send_bundle_quic(
            quic_client,
            quic_peer,
            bundle_path,
            manifest.clone(),
            chunk_size,
            Some(cipher),
        ),
    )
    .await;

    match quic_attempt {
        Ok(Ok(metrics)) => Ok(metrics),
        _ => send_bundle_ws_relay(ws_relay, bundle_path, manifest, chunk_size, cipher).await,
    }
}

/// Completes the receiver pipeline using our existing `archive::audit_bundle_zip` and
/// `archive::place_into_import` (including EXDEV rename -> copy+delete fallback).
pub fn verify_and_promote_received_bundle(
    received_zip: &Path,
    expected_checksum: &str,
    edms_root: &Path,
    collection_name: &str,
) -> Result<PathBuf, ShareError> {
    let report = audit_bundle_zip(received_zip, expected_checksum)?;
    if !report.has_manifest {
        return Err(ShareError::SourceInput(
            "received bundle missing repoview-manifest.json".into(),
        ));
    }
    place_into_import(received_zip, edms_root, collection_name)
}

/// Keep TcpStream import cleanly checked if callers test raw TCP setup alongside WS.
#[allow(dead_code)]
pub async fn measure_tcp_connect(addr: SocketAddr) -> Result<(), ShareError> {
    let _ = TcpStream::connect(addr).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::share::aggregator::{AggregateConfig, EndpointEntry, aggregate_collection};
    use crate::share::session::{SessionInitConfig, ShareSessionManager, ShareSource};
    use tempfile::tempdir;

    fn stage_sample_bundle(root: &Path, collection: &str, payload_bytes: usize) -> (PathBuf, ShareManifest) {
        let eqp = root.join("storage").join("globalEQPData").join("E0001-AAA");
        fs::create_dir_all(&eqp).unwrap();
        let body: String = (0..payload_bytes).map(|i| (b'a' + (i % 26) as u8) as char).collect();
        fs::write(eqp.join("qp1_request.json"), format!(r#"{{"body":"{body}"}}"#)).unwrap();

        let mgr = ShareSessionManager::from_edms_root(root);
        let init = mgr.init_session(SessionInitConfig::new(collection)).unwrap();
        let agg = aggregate_collection(AggregateConfig {
            session_dir: init.session_dir.clone(),
            collection_name: collection.to_string(),
            eqp_root: root.join("storage").join("globalEQPData"),
            endpoints: vec![EndpointEntry {
                eid: "E0001-AAA".into(),
                endpoint_url: None,
            }],
            extra_manifest_meta: None,
        })
        .unwrap();

        let manifest = mgr
            .stage_source(&init.manifest.session_id, ShareSource::Directory(agg.staged_dir))
            .unwrap();
        (init.session_dir.join("bundle.zip"), manifest)
    }

    #[test]
    fn x25519_hkdf_aead_roundtrip_and_replay_protection() {
        let alice = PeerKeypair::generate();
        let bob = PeerKeypair::generate();
        let c_alice = ShareE2eCipher::derive(&alice, &bob.public, "sess-e2e-1").unwrap();
        let c_bob = ShareE2eCipher::derive(&bob, &alice.public, "sess-e2e-1").unwrap();

        let ct = c_alice.seal(0, b"secret payload chunk").unwrap();
        assert_ne!(ct, b"secret payload chunk");
        assert_eq!(c_bob.open(0, &ct).unwrap(), b"secret payload chunk");

        // Reordered / replayed seq must fail authentication
        assert!(matches!(c_bob.open(1, &ct), Err(ShareError::ChecksumMismatch { .. })));

        // Wrong session_id salt derives different key
        let c_wrong_sess = ShareE2eCipher::derive(&bob, &alice.public, "sess-e2e-other").unwrap();
        assert!(c_wrong_sess.open(0, &ct).is_err());
    }

    #[tokio::test]
    async fn stun_binding_loopback_roundtrip() {
        let srv_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let srv_addr = srv_sock.local_addr().unwrap();

        let srv_task = tokio::spawn(async move {
            let mut buf = [0u8; 64];
            let (n, peer) = srv_sock.recv_from(&mut buf).await.unwrap();
            assert_eq!(n, 20);
            let mut tx = [0u8; 12];
            tx.copy_from_slice(&buf[8..20]);
            let resp = build_stun_binding_response(tx, peer);
            srv_sock.send_to(&resp, peer).await.unwrap();
        });

        let cli_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let expected_local = cli_sock.local_addr().unwrap();
        let discovered = stun_discover_addr(&cli_sock, srv_addr, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(discovered, expected_local);
        srv_task.await.unwrap();
    }

    #[tokio::test]
    async fn quic_64k_e2e_transfer_promotes_into_imports() {
        let tmp = tempdir().unwrap();
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        let (bundle_path, manifest) = stage_sample_bundle(&src_root, "quic_col", 150_000);
        let expected_sha = manifest.file_checksum.clone().unwrap();

        let alice = PeerKeypair::generate();
        let bob = PeerKeypair::generate();
        let c_send = ShareE2eCipher::derive(&alice, &bob.public, &manifest.session_id).unwrap();
        let c_recv = ShareE2eCipher::derive(&bob, &alice.public, &manifest.session_id).unwrap();

        let srv_id = EphemeralQuicIdentity::generate().unwrap();
        let pinned = srv_id.cert_sha256;
        let (srv_ep, srv_addr) =
            make_quic_server_endpoint("127.0.0.1:0".parse().unwrap(), srv_id).unwrap();
        let cli_ep = make_quic_client_endpoint(pinned).unwrap();

        let dst_zip = dst_root.join("temp").join("share").join("recv.zip");
        let recv_task = tokio::spawn(async move {
            receive_bundle_quic(&srv_ep, &dst_zip, Some(&c_recv)).await
        });

        let send_metrics = send_bundle_quic(
            &cli_ep,
            srv_addr,
            &bundle_path,
            manifest,
            STREAM_CHUNK_SIZE_64K,
            Some(&c_send),
        )
        .await
        .unwrap();
        let recv_metrics = recv_task.await.unwrap().unwrap();

        assert_eq!(send_metrics.sha256_hex, expected_sha);
        assert_eq!(recv_metrics.sha256_hex, expected_sha);
        assert_eq!(send_metrics.bytes_transferred, recv_metrics.bytes_transferred);

        let placed = verify_and_promote_received_bundle(
            &dst_root.join("temp").join("share").join("recv.zip"),
            &expected_sha,
            &dst_root,
            "quic_col",
        )
        .unwrap();
        assert!(placed.is_file());
    }

    #[tokio::test]
    async fn quic_timeout_falls_back_cleanly_to_e2e_ws_relay() {
        let tmp = tempdir().unwrap();
        let src_root = tmp.path().join("src");
        let dst_root = tmp.path().join("dst");
        let (bundle_path, manifest) = stage_sample_bundle(&src_root, "ws_fallback_col", 120_000);
        let expected_sha = manifest.file_checksum.clone().unwrap();

        let alice = PeerKeypair::generate();
        let bob = PeerKeypair::generate();
        let c_send = ShareE2eCipher::derive(&alice, &bob.public, &manifest.session_id).unwrap();
        let c_recv = ShareE2eCipher::derive(&bob, &alice.public, &manifest.session_id).unwrap();

        // Bind a UDP socket that drops everything (simulates enterprise firewall / symmetric NAT)
        let blackhole_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let blackhole_addr = blackhole_udp.local_addr().unwrap();

        let (relay_addr, relay_handle) = spawn_stateless_ws_relay().await.unwrap();
        let cli_ep = make_quic_client_endpoint([0u8; 32]).unwrap();

        let dst_zip = dst_root.join("temp").join("share").join("ws_recv.zip");
        let dst_zip_clone = dst_zip.clone();
        let recv_task = tokio::spawn(async move {
            receive_bundle_ws_relay(relay_addr, &dst_zip_clone, &c_recv).await
        });

        let metrics = send_bundle_quic_or_ws_fallback(
            &cli_ep,
            blackhole_addr,
            Duration::from_millis(250),
            relay_addr,
            &bundle_path,
            manifest,
            STREAM_CHUNK_SIZE_64K,
            &c_send,
        )
        .await
        .unwrap();

        let recv_metrics = recv_task.await.unwrap().unwrap();
        let _ = relay_handle.await;

        assert_eq!(metrics.transport, ActiveTransport::EncryptedWsRelay);
        assert_eq!(recv_metrics.sha256_hex, expected_sha);

        let placed = verify_and_promote_received_bundle(
            &dst_zip,
            &expected_sha,
            &dst_root,
            "ws_fallback_col",
        )
        .unwrap();
        assert!(placed.is_file());
    }
}
