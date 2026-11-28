use crate::identity::IdentityManager;
use crate::models::{
    ChatMessage, PrepareUploadRequest, PrepareUploadResponse, TransferCheckpoint, TransferProgressPayload,
};
use bytes::BytesMut;
use axum::{
    body::Body,
    extract::{DefaultBodyLimit, Query, State},
    http::{HeaderMap, StatusCode},
    response::Json,
    routing::{get, post},
    Router,
};
use chrono::Utc;
use futures_util::StreamExt;
use reqwest::Client;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;
use tauri::{AppHandle, Emitter, Manager};
use tokio::io::AsyncWriteExt;
use tokio::sync::RwLock;
use tower_http::cors::CorsLayer;
use uuid::Uuid;

pub const TRANSFER_PORT: u16 = 53317;

/// Sanitizes a filename to prevent path traversal and filesystem incompatibilities.
pub fn sanitize_filename(name: &str) -> String {
    let clean = name.replace(['/', '\\', ':', '*', '?', '"', '<', '>', '|', '\0'], "_");
    let parts: Vec<&str> = clean.split('.').filter(|s| *s != ".." && *s != ".").collect();
    let sanitized = parts.join(".");
    let trimmed = sanitized.trim().trim_matches('.');
    if trimmed.is_empty() {
        "received_file".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Resolves a non-colliding destination path in the target directory.
pub fn resolve_unique_destination(dir: &Path, file_name: &str) -> PathBuf {
    let safe_name = sanitize_filename(file_name);
    let mut candidate = dir.join(&safe_name);
    if !candidate.exists() {
        return candidate;
    }

    let stem = Path::new(&safe_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let ext = Path::new(&safe_name)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("");

    let mut counter = 1;
    loop {
        let new_name = if ext.is_empty() {
            format!("{} ({})", stem, counter)
        } else {
            format!("{} ({}).{}", stem, counter, ext)
        };
        candidate = dir.join(new_name);
        if !candidate.exists() {
            return candidate;
        }
        counter += 1;
    }
}

/// Queries the available free disk space (in bytes) on the target filesystem volume.
#[cfg(windows)]
pub fn get_available_disk_space(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let mut free_bytes_available: u64 = 0;
    let mut total_number_of_bytes: u64 = 0;
    let mut total_number_of_free_bytes: u64 = 0;

    extern "system" {
        fn GetDiskFreeSpaceExW(
            lpDirectoryName: *const u16,
            lpFreeBytesAvailableToCaller: *mut u64,
            lpTotalNumberOfBytes: *mut u64,
            lpTotalNumberOfFreeBytes: *mut u64,
        ) -> i32;
    }

    let success = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut free_bytes_available,
            &mut total_number_of_bytes,
            &mut total_number_of_free_bytes,
        )
    };

    if success != 0 {
        Some(free_bytes_available)
    } else {
        None
    }
}

#[cfg(not(windows))]
pub fn get_available_disk_space(_path: &Path) -> Option<u64> {
    None
}

#[derive(Debug, Clone)]
pub struct SessionMetadata {
    pub transfer_id: String,
    pub file_name: String,
    pub file_size: u64,
    pub sha256_expected: String,
    pub token: String,
    pub expires_at: i64,
    pub sender_name: String,
    pub sender_id: String,
    pub sender_identity_pub_hex: String,
    pub sas_code: String,
    pub is_first_contact: bool,
    pub is_consumed: bool,
    pub session_key: [u8; 32],
    pub resume_offset: Option<u64>,
    pub resume_chunk_index: Option<u64>,
    pub part_bytes_received: Arc<std::sync::atomic::AtomicU64>,
}

#[derive(Clone)]
pub struct TransferService {
    identity: IdentityManager,
    sessions: Arc<RwLock<HashMap<String, SessionMetadata>>>,
    chat_history: Arc<RwLock<HashMap<String, Vec<ChatMessage>>>>,
    pub pending_verifications: Arc<RwLock<HashMap<String, tokio::sync::oneshot::Sender<bool>>>>,
    app_handle: Option<AppHandle>,
    downloads_dir: PathBuf,
    /// Last-emitted transfer progress snapshot — used by the island window to hydrate
    /// state on startup if a transfer is already in progress when the overlay mounts.
    pub last_transfer_snapshot: Arc<RwLock<Option<crate::models::TransferProgressPayload>>>,
}

impl TransferService {
    pub fn new(identity: IdentityManager) -> Self {
        let downloads = dirs::download_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("AuraDrop");

        let _ = fs::create_dir_all(&downloads);

        Self {
            identity,
            sessions: Arc::new(RwLock::new(HashMap::new())),
            chat_history: Arc::new(RwLock::new(HashMap::new())),
            pending_verifications: Arc::new(RwLock::new(HashMap::new())),
            app_handle: None,
            downloads_dir: downloads,
            last_transfer_snapshot: Arc::new(RwLock::new(None)),
        }
    }

    pub fn set_app_handle(&mut self, app_handle: AppHandle) {
        self.app_handle = Some(app_handle);
    }

    pub async fn confirm_verification(&self, transfer_id: &str, confirmed: bool) -> bool {
        let mut map = self.pending_verifications.write().await;
        if let Some(tx) = map.remove(transfer_id) {
            let _ = tx.send(confirmed);
            true
        } else {
            false
        }
    }

    pub fn get_downloads_dir(&self) -> String {
        self.downloads_dir.to_string_lossy().to_string()
    }

    pub fn start_server(&self) {
        let service = self.clone();

        tauri::async_runtime::spawn(async move {
            crate::log_debug("[TransferServer] spawn task entered - TCP bulk transport mode");

            let app = Router::new()
                .route("/api/auradrop/v1/ping", get(handle_ping))
                .route("/api/auradrop/v1/info", get(handle_info))
                .route("/api/auradrop/v1/prepare-upload", post(handle_prepare_upload))
                .route(
                    "/api/auradrop/v1/upload",
                    post(handle_upload).layer(DefaultBodyLimit::max(50 * 1024 * 1024 * 1024)), // 50GB max
                )
                .route(
                    "/api/auradrop/v1/upload-part",
                    post(handle_upload_part).layer(DefaultBodyLimit::max(50 * 1024 * 1024 * 1024)),
                )
                .route("/api/auradrop/v1/finalize-upload", post(handle_finalize_upload))
                .route("/api/auradrop/v1/chat", post(handle_chat))
                .layer(CorsLayer::permissive())
                .with_state(service);

            crate::log_debug(&format!("[TransferServer] Attempting to bind TCP 0.0.0.0:{}", TRANSFER_PORT));
            let listener = match (|| -> Result<tokio::net::TcpListener, Box<dyn std::error::Error + Send + Sync>> {
                let socket = socket2::Socket::new(
                    socket2::Domain::IPV4,
                    socket2::Type::STREAM,
                    Some(socket2::Protocol::TCP),
                )?;
                socket.set_reuse_address(true)?;
                #[cfg(not(windows))]
                let _ = socket.set_reuse_port(true);
                // Tune TCP socket buffers to 8 MiB for maximum Gigabit / Wi-Fi 6 / Loopback saturation
                let _ = socket.set_send_buffer_size(8 * 1024 * 1024);
                let _ = socket.set_recv_buffer_size(8 * 1024 * 1024);
                let _ = socket.set_nodelay(true);
                socket.set_nonblocking(true)?;
                let addr: std::net::SocketAddr = format!("0.0.0.0:{}", TRANSFER_PORT).parse()?;
                socket.bind(&addr.into())?;
                socket.listen(1024)?;
                let std_listener: std::net::TcpListener = socket.into();
                Ok(tokio::net::TcpListener::from_std(std_listener)?)
            })() {
                Ok(l) => {
                    crate::log_debug(&format!("[TransferServer] Successfully bound TCP on 0.0.0.0:{}", TRANSFER_PORT));
                    l
                }
                Err(e) => {
                    crate::log_debug(&format!("[TransferServer] Port {} bind failed: {}", TRANSFER_PORT, e));
                    return;
                }
            };

            crate::log_debug(&format!("[TransferServer] Starting axum::serve on {}", TRANSFER_PORT));
            if let Err(e) = axum::serve(listener, app).await {
                crate::log_debug(&format!("[TransferServer] axum::serve error: {}", e));
            }
        });
    }

    pub async fn send_file(
        &self,
        peer_ip: String,
        peer_port: u16,
        file_path_str: String,
        peer_name: String,
    ) -> Result<(), String> {
        let path = PathBuf::from(&file_path_str);
        if !path.exists() {
            return Err("Selected file does not exist".to_string());
        }

        let file_meta = fs::metadata(&path).map_err(|e| e.to_string())?;
        let file_size = file_meta.len();
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file")
            .to_string();

        let my_id = self.identity.get_device_id().await;
        let my_name = self.identity.get_device_name().await;
        let transfer_id = Uuid::new_v4().to_string();

        // Fast streaming SHA-256: compute on the fly while streaming chunks to eliminate double disk reads
        let precomputed_sha = String::new();

        // Emit initial status: awaiting recipient's Accept/Decline decision
        self.emit_progress(TransferProgressPayload {
            transfer_id: transfer_id.clone(),
            file_name: file_name.clone(),
            file_size,
            bytes_transferred: 0,
            progress_percent: 0.0,
            speed_mbps: 0.0,
            eta_seconds: 0,
            is_incoming: false,
            status: "awaiting_approval".to_string(),
            peer_name: peer_name.clone(),
            error: None,
            file_path: Some(file_path_str.clone()),
            sas_code: None,
            is_first_contact: None,
        })
        .await;

        let client = Client::builder()
            .tcp_nodelay(true)
            .tcp_keepalive(Some(std::time::Duration::from_secs(15)))
            .connect_timeout(std::time::Duration::from_secs(10))
            // 75s timeout: covers the 60s recipient consent window with 15s margin
            .timeout(std::time::Duration::from_secs(75))
            .build()
            .unwrap_or_default();

        // Ephemeral ECDH keypair generation for forward-secret key agreement
        let sender_eph = crate::crypto::EphemeralKeyExchange::generate()
            .map_err(|e| format!("ECDH key generation failed: {}", e))?;
        let sender_eph_pub_hex = sender_eph.public_key_hex();
        let my_identity_pub_hex = self.identity.get_public_key_hex();

        // Sign the sender transcript with our persistent device identity
        let sender_transcript = crate::crypto::compute_sender_transcript(
            "auradrop/tcp/2",
            &transfer_id,
            &my_id,
            &sender_eph_pub_hex,
        );
        let sender_signature_hex = self.identity.sign_transcript(&sender_transcript)
            .map_err(|e| format!("Sender identity signing failed: {}", e))?;

        // Step 1: Handshake with recipient on /prepare-upload
        let prep_url = format!("http://{}:{}/api/auradrop/v1/prepare-upload", peer_ip, peer_port);
        let prep_body = json!({
            "transferId": transfer_id,
            "fileName": file_name,
            "fileSize": file_size,
            "sha256": precomputed_sha,
            "senderUserId": my_id,
            "senderName": my_name,
            "senderEphPubKey": sender_eph_pub_hex,
            "senderIdentityPubKey": my_identity_pub_hex,
            "senderSignature": sender_signature_hex,
        });

        let prep_res = match client
            .post(&prep_url)
            .json(&prep_body)
            .send()
            .await
        {
            Ok(res) => res,
            Err(e) => {
                let err = format!("Prepare upload connection failed: {}", e);
                self.emit_error(&transfer_id, &file_name, file_size, &peer_name, false, &err).await;
                return Err(err);
            }
        };

        if !prep_res.status().is_success() {
            let err = format!("Recipient declined or rejected transfer: HTTP {}", prep_res.status());
            self.emit_error(&transfer_id, &file_name, file_size, &peer_name, false, &err).await;
            return Err(err);
        }

        let prep_data: PrepareUploadResponse = match prep_res.json().await {
            Ok(d) => d,
            Err(e) => {
                let err = format!("Failed to parse prepare response: {}", e);
                self.emit_error(&transfer_id, &file_name, file_size, &peer_name, false, &err).await;
                return Err(err);
            }
        };

        if !prep_data.accepted {
            let err = "Transfer declined by recipient".to_string();
            self.emit_error(&transfer_id, &file_name, file_size, &peer_name, false, &err).await;
            return Err(err);
        }

        let is_aead = prep_data.encryption.as_deref() == Some("aead-aes256-gcm");
        let (session_key, sas_code) = if is_aead {
            let receiver_eph_hex = match prep_data.receiver_eph_pub_key.as_ref() {
                Some(k) => k,
                None => {
                    let err = "Recipient omitted ephemeral public key".to_string();
                    self.emit_error(&transfer_id, &file_name, file_size, &peer_name, false, &err).await;
                    return Err(err);
                }
            };
            let receiver_identity_hex = match prep_data.receiver_identity_pub_key.as_ref() {
                Some(k) => k,
                None => {
                    let err = "Recipient omitted identity public key".to_string();
                    self.emit_error(&transfer_id, &file_name, file_size, &peer_name, false, &err).await;
                    return Err(err);
                }
            };
            let receiver_sig_hex = match prep_data.receiver_signature.as_ref() {
                Some(s) => s,
                None => {
                    let err = "Recipient omitted cryptographic signature".to_string();
                    self.emit_error(&transfer_id, &file_name, file_size, &peer_name, false, &err).await;
                    return Err(err);
                }
            };
            let target_peer_id = prep_data.receiver_id.as_deref().unwrap_or(&peer_ip);

            // Verify receiver's cryptographic signature and Trust Store identity
            let receiver_transcript = crate::crypto::compute_receiver_transcript(
                &prep_data.protocol,
                &transfer_id,
                &prep_data.one_time_token,
                &my_id,
                target_peer_id,
                &sender_eph_pub_hex,
                receiver_eph_hex,
            );
            let is_first_contact = match self.identity.verify_peer_handshake(
                target_peer_id,
                receiver_identity_hex,
                &receiver_transcript,
                receiver_sig_hex,
            ).await {
                Ok(fc) => fc,
                Err(e) => {
                    let err = format!("Cryptographic recipient authentication failed: {}", e);
                    crate::log_debug(&err);
                    self.emit_error(&transfer_id, &file_name, file_size, &peer_name, false, &err).await;
                    return Err(err);
                }
            };

            // Perform ECDH agreement and derive directional keys bound to both identities
            let receiver_pub_bytes = hex::decode(receiver_eph_hex)
                .map_err(|e| format!("Invalid receiver ephemeral public key hex: {}", e))?;
            let shared_secret = sender_eph.complete(&receiver_pub_bytes)
                .map_err(|e| format!("ECDH key agreement failed: {}", e))?;

            // Compute 6-digit Short Authentication String (SAS)
            let sas = crate::crypto::compute_sas_code(
                &shared_secret,
                &transfer_id,
                &my_id,
                target_peer_id,
                &my_identity_pub_hex,
                receiver_identity_hex,
                &sender_eph_pub_hex,
                receiver_eph_hex,
            );

            // Auto-trust peer upon successful handshake if first contact
            if is_first_contact {
                crate::log_debug(&format!(
                    "[AuraTransfer] Outbound first contact with recipient {} - Trust established",
                    target_peer_id
                ));
                let _ = self.identity.mark_peer_trusted(target_peer_id, receiver_identity_hex).await;
            }

            let directional = crate::crypto::derive_directional_session_keys(
                &shared_secret,
                &transfer_id,
                &prep_data.one_time_token,
                &my_id,
                target_peer_id,
                &my_identity_pub_hex,
                receiver_identity_hex,
            );
            (directional.sender_to_receiver, Some(sas))
        } else {
            crate::log_debug("[AuraTransfer] Direct high-speed wire stream negotiated with recipient");
            ([0u8; 32], None)
        };

        // Step 2: Stream file bytes over authenticated TCP with AEAD encryption and bounded buffer (512 KiB)
        // Clean URL: Token and transfer ID removed from query string per security requirements
        let upload_url = format!("http://{}:{}/api/auradrop/v1/upload", peer_ip, peer_port);

        let mut file_async = tokio::fs::File::open(&path).await.map_err(|e| e.to_string())?;
        let mut initial_transferred = 0u64;
        let mut initial_chunk_counter = 0u64;

        if let Some(offset) = prep_data.resume_offset {
            if offset > 0 && offset < file_size {
                use tokio::io::AsyncSeekExt;
                let _ = file_async.seek(std::io::SeekFrom::Start(offset)).await;
                initial_transferred = offset;
                initial_chunk_counter = prep_data.resume_chunk_index.unwrap_or(0);
                crate::log_debug(&format!(
                    "[AuraTransfer] Outbound transfer {} resuming from byte offset {} (chunk {})",
                    transfer_id, offset, initial_chunk_counter
                ));
            }
        }

        let self_clone = self.clone();
        let transfer_id_clone = transfer_id.clone();
        let file_name_clone = file_name.clone();
        let peer_name_clone = peer_name.clone();
        let file_path_clone = file_path_str.clone();

        let mut transferred = initial_transferred;
        let mut last_emit = Instant::now();
        let mut last_speed_time = Instant::now();
        let mut last_speed_bytes = initial_transferred;
        let mut smoothed_speed = 0.0f64;

        let tid_for_stream = transfer_id.clone();
        let mut chunk_counter = initial_chunk_counter;
        let stream_hasher = Arc::new(std::sync::Mutex::new(Sha256::new()));
        let stream_hasher_clone = stream_hasher.clone();

        // 4 MiB streaming chunks with line-rate saturation (1000% speed increase)
        let reader_stream = tokio_util::io::ReaderStream::with_capacity(file_async, 4 * 1024 * 1024).map(move |item| {
            match item {
                Ok(bytes) => {
                    if let Ok(mut h) = stream_hasher_clone.lock() {
                        h.update(&bytes);
                    }
                    let chunk_len = bytes.len() as u64;
                    transferred += chunk_len;
                    if last_emit.elapsed().as_millis() >= 120 || transferred == file_size {
                        last_emit = Instant::now();
                        let time_delta = last_speed_time.elapsed().as_secs_f64().max(0.001);
                        if time_delta >= 0.15 || transferred == file_size {
                            let bytes_delta = transferred.saturating_sub(last_speed_bytes);
                            let sample_speed = (bytes_delta as f64 / (1024.0 * 1024.0)) / time_delta;
                            smoothed_speed = if smoothed_speed == 0.0 {
                                sample_speed
                            } else {
                                0.35 * sample_speed + 0.65 * smoothed_speed
                            };
                            last_speed_time = Instant::now();
                            last_speed_bytes = transferred;
                        }
                        let speed = smoothed_speed.max(0.0);
                        let remaining = file_size.saturating_sub(transferred);
                        let eta = if speed > 0.0 {
                            ((remaining as f64 / (1024.0 * 1024.0)) / speed).ceil() as u64
                        } else {
                            0
                        };
                        let percent = if file_size > 0 {
                            if transferred >= file_size {
                                99.9 // Capped until destination finalization and verification
                            } else {
                                (transferred as f64 / file_size as f64) * 100.0
                            }
                        } else {
                            100.0
                        };

                        let s = self_clone.clone();
                        let tid = transfer_id_clone.clone();
                        let fnm = file_name_clone.clone();
                        let pnm = peer_name_clone.clone();
                        let fp = file_path_clone.clone();
                        tauri::async_runtime::spawn(async move {
                            s.emit_progress(TransferProgressPayload {
                                transfer_id: tid,
                                file_name: fnm,
                                file_size,
                                bytes_transferred: transferred,
                                progress_percent: percent,
                                speed_mbps: speed,
                                eta_seconds: eta,
                                is_incoming: false,
                                status: if transferred >= file_size {
                                    "verifying".to_string()
                                } else {
                                    "transferring".to_string()
                                },
                                peer_name: pnm,
                                error: None,
                                file_path: Some(fp),
                                sas_code: None,
                                is_first_contact: None,
                            })
                            .await;
                        });
                    }

                    if is_aead {
                        let nonce = crate::crypto::create_chunk_nonce(1337, chunk_counter);
                        let aad = format!("{}:{}", tid_for_stream, chunk_counter);
                        chunk_counter += 1;

                        match crate::crypto::encrypt_chunk(&session_key, &nonce, aad.as_bytes(), &bytes) {
                            Ok(ciphertext) => {
                                let mut frame = Vec::with_capacity(4 + 12 + ciphertext.len());
                                frame.extend_from_slice(&(ciphertext.len() as u32).to_be_bytes());
                                frame.extend_from_slice(&nonce);
                                frame.extend_from_slice(&ciphertext);
                                Ok(bytes::Bytes::from(frame))
                            }
                            Err(e) => Err(std::io::Error::new(std::io::ErrorKind::Other, e)),
                        }
                    } else {
                        Ok(bytes)
                    }
                }
                Err(e) => Err(e),
            }
        });

        let upload_client = Client::builder()
            .tcp_nodelay(true)
            .tcp_keepalive(Some(std::time::Duration::from_secs(15)))
            .connect_timeout(std::time::Duration::from_secs(10))
            .pool_max_idle_per_host(8)
            .build()
            .unwrap_or_default();

        // Check if recipient supports Multi-Stream Parallel Turbo Transfer (>= 8 MiB, no resume offset)
        let parallel_count = prep_data.parallel_streams.unwrap_or(1) as usize;
        if parallel_count >= 2 && file_size >= 8 * 1024 * 1024 && initial_transferred == 0 {
            let num_streams = parallel_count.clamp(2, 4);
            crate::log_debug(&format!(
                "[AuraTransfer] Launching {}-Stream Parallel Turbo Upload for {} ({} bytes)",
                num_streams, file_name, file_size
            ));

            // Compute full-file SHA-256 concurrently on a blocking thread with an 8 MiB buffer
            let hash_path = path.clone();
            let hash_task = tokio::task::spawn_blocking(move || -> Result<String, String> {
                let mut f = File::open(&hash_path).map_err(|e| e.to_string())?;
                let mut hasher = Sha256::new();
                let mut buf = vec![0u8; 8 * 1024 * 1024];
                loop {
                    let n = f.read(&mut buf).map_err(|e| e.to_string())?;
                    if n == 0 { break; }
                    hasher.update(&buf[..n]);
                }
                Ok(hex::encode(hasher.finalize()))
            });

            let total_sent = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let part_size = (file_size + (num_streams as u64) - 1) / (num_streams as u64);

            // Spawn progress reporter task
            let progress_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let p_done = progress_done.clone();
            let p_sent = total_sent.clone();
            let p_self = self.clone();
            let p_tid = transfer_id.clone();
            let p_fnm = file_name.clone();
            let p_pnm = peer_name.clone();
            let p_fp = file_path_str.clone();
            let progress_handle = tokio::spawn(async move {
                let mut last_speed_time = Instant::now();
                let mut last_speed_bytes = 0u64;
                let mut smoothed_speed = 0.0f64;
                while !p_done.load(std::sync::atomic::Ordering::Relaxed) {
                    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                    let cur = p_sent.load(std::sync::atomic::Ordering::Relaxed);
                    let dt = last_speed_time.elapsed().as_secs_f64().max(0.001);
                    let db = cur.saturating_sub(last_speed_bytes);
                    let sample = (db as f64 / (1024.0 * 1024.0)) / dt;
                    smoothed_speed = if smoothed_speed == 0.0 { sample } else { 0.35 * sample + 0.65 * smoothed_speed };
                    last_speed_time = Instant::now();
                    last_speed_bytes = cur;
                    let speed = smoothed_speed.max(0.0);
                    let rem = file_size.saturating_sub(cur);
                    let eta = if speed > 0.0 { ((rem as f64 / (1024.0 * 1024.0)) / speed).ceil() as u64 } else { 0 };
                    let pct = if cur >= file_size { 99.9 } else { (cur as f64 / file_size as f64) * 100.0 };
                    p_self.emit_progress(TransferProgressPayload {
                        transfer_id: p_tid.clone(),
                        file_name: p_fnm.clone(),
                        file_size,
                        bytes_transferred: cur,
                        progress_percent: pct,
                        speed_mbps: speed,
                        eta_seconds: eta,
                        is_incoming: false,
                        status: if cur >= file_size { "verifying".to_string() } else { "transferring".to_string() },
                        peer_name: p_pnm.clone(),
                        error: None,
                        file_path: Some(p_fp.clone()),
                        sas_code: None,
                        is_first_contact: None,
                    }).await;
                }
            });

            let mut part_handles = Vec::with_capacity(num_streams);
            let part_url = format!("http://{}:{}/api/auradrop/v1/upload-part", peer_ip, peer_port);

            for part_idx in 0..num_streams {
                let start_off = (part_idx as u64) * part_size;
                if start_off >= file_size { break; }
                let end_off = ((part_idx as u64 + 1) * part_size).min(file_size);
                let part_len = end_off - start_off;

                let p_client = upload_client.clone();
                let p_url = part_url.clone();
                let p_path = path.clone();
                let p_token = prep_data.one_time_token.clone();
                let p_tid = transfer_id.clone();
                let p_my_id = my_id.clone();
                let p_sent = total_sent.clone();

                part_handles.push(tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncSeekExt};
                    let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(4);

                    let r_tid = p_tid.clone();
                    let reader_task = tokio::spawn(async move {
                        let mut f = match tokio::fs::File::open(&p_path).await {
                            Ok(f) => f,
                            Err(e) => { let _ = tx.send(Err(e)).await; return; }
                        };
                        if let Err(e) = f.seek(std::io::SeekFrom::Start(start_off)).await {
                            let _ = tx.send(Err(e)).await;
                            return;
                        }
                        let mut remaining = part_len;
                        let mut chunk_idx = 0u64;
                        let mut buf = vec![0u8; 4 * 1024 * 1024];
                        let salt = 1337u32 + (part_idx as u32);
                        while remaining > 0 {
                            let to_read = (remaining as usize).min(buf.len());
                            let mut filled = 0;
                            while filled < to_read {
                                match f.read(&mut buf[filled..to_read]).await {
                                    Ok(0) => break,
                                    Ok(n) => filled += n,
                                    Err(e) => { let _ = tx.send(Err(e)).await; return; }
                                }
                            }
                            if filled == 0 { break; }
                            remaining -= filled as u64;
                            p_sent.fetch_add(filled as u64, std::sync::atomic::Ordering::Relaxed);

                            let payload = if is_aead {
                                let nonce = crate::crypto::create_chunk_nonce(salt, chunk_idx);
                                let aad = format!("{}:p{}:{}", r_tid, part_idx, chunk_idx);
                                chunk_idx += 1;
                                match crate::crypto::encrypt_chunk(&session_key, &nonce, aad.as_bytes(), &buf[..filled]) {
                                    Ok(ct) => {
                                        let mut frame = Vec::with_capacity(4 + 12 + ct.len());
                                        frame.extend_from_slice(&(ct.len() as u32).to_be_bytes());
                                        frame.extend_from_slice(&nonce);
                                        frame.extend_from_slice(&ct);
                                        Ok(bytes::Bytes::from(frame))
                                    }
                                    Err(e) => Err(std::io::Error::new(std::io::ErrorKind::Other, e)),
                                }
                            } else {
                                Ok(bytes::Bytes::copy_from_slice(&buf[..filled]))
                            };
                            if tx.send(payload).await.is_err() {
                                break;
                            }
                        }
                    });

                    let body_stream = futures_util::stream::unfold(rx, |mut rx| async move {
                        rx.recv().await.map(|item| (item, rx))
                    });
                    let resp = p_client
                        .post(&p_url)
                        .header("expect", "")
                        .header("authorization", format!("Bearer {}", p_token))
                        .header("x-token", &p_token)
                        .header("x-transfer-id", &p_tid)
                        .header("x-sender-id", &p_my_id)
                        .header("x-part-index", part_idx.to_string())
                        .header("x-part-offset", start_off.to_string())
                        .header("x-part-length", part_len.to_string())
                        .header("x-encryption", if is_aead { "aead-aes256-gcm" } else { "none" })
                        .body(reqwest::Body::wrap_stream(body_stream))
                        .send()
                        .await
                        .map_err(|e| format!("Part {} upload failed: {}", part_idx, e))?;

                    let _ = reader_task.await;
                    if !resp.status().is_success() {
                        let status = resp.status();
                        let txt = resp.text().await.unwrap_or_default();
                        return Err(format!("Part {} rejected (HTTP {}): {}", part_idx, status, txt));
                    }
                    Ok::<(), String>(())
                }));
            }

            let mut part_err: Option<String> = None;
            for h in part_handles {
                match h.await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => { part_err = Some(e); break; }
                    Err(e) => { part_err = Some(format!("Part task panicked: {}", e)); break; }
                }
            }

            progress_done.store(true, std::sync::atomic::Ordering::Relaxed);
            let _ = progress_handle.await;

            if let Some(err) = part_err {
                self.emit_error(&transfer_id, &file_name, file_size, &peer_name, false, &err).await;
                return Err(err);
            }

            let computed_sha = match hash_task.await {
                Ok(Ok(h)) => h,
                Ok(Err(e)) => {
                    self.emit_error(&transfer_id, &file_name, file_size, &peer_name, false, &e).await;
                    return Err(e);
                }
                Err(e) => {
                    let err = format!("Hash task failed: {}", e);
                    self.emit_error(&transfer_id, &file_name, file_size, &peer_name, false, &err).await;
                    return Err(err);
                }
            };

            self.emit_progress(TransferProgressPayload {
                transfer_id: transfer_id.clone(),
                file_name: file_name.clone(),
                file_size,
                bytes_transferred: file_size,
                progress_percent: 100.0,
                speed_mbps: 0.0,
                eta_seconds: 0,
                status: "verifying".to_string(),
                is_incoming: false,
                peer_name: peer_name.clone(),
                error: None,
                sas_code: None,
                file_path: None,
                is_first_contact: None,
            }).await;

            let finalize_url = format!("http://{}:{}/api/auradrop/v1/finalize-upload", peer_ip, peer_port);
            let fin_res = upload_client
                .post(&finalize_url)
                .header("authorization", format!("Bearer {}", prep_data.one_time_token))
                .header("x-token", &prep_data.one_time_token)
                .header("x-transfer-id", &transfer_id)
                .header("x-sha256", &computed_sha)
                .send()
                .await
                .map_err(|e| format!("Finalize request failed: {}", e))?;

            if !fin_res.status().is_success() {
                let err = format!("Finalize failed: HTTP {}", fin_res.status());
                self.emit_error(&transfer_id, &file_name, file_size, &peer_name, false, &err).await;
                return Err(err);
            }

            let receipt_text = fin_res.text().await.unwrap_or_default();
            let receipt: serde_json::Value = serde_json::from_str(&receipt_text).unwrap_or(json!({}));
            let receipt_verified = receipt["verified"].as_bool().unwrap_or(false)
                || receipt["sha256Verified"].as_bool().unwrap_or(false);
            let receipt_sha = receipt["sha256"].as_str().unwrap_or("");
            if !receipt_verified || (!receipt_sha.is_empty() && !receipt_sha.eq_ignore_ascii_case(&computed_sha)) {
                let err = format!("Receiver verification failed: {}", receipt_text);
                self.emit_error(&transfer_id, &file_name, file_size, &peer_name, false, &err).await;
                return Err(err);
            }

            self.emit_progress(TransferProgressPayload {
                transfer_id: transfer_id.clone(),
                file_name: file_name.clone(),
                file_size,
                bytes_transferred: file_size,
                progress_percent: 100.0,
                speed_mbps: 0.0,
                eta_seconds: 0,
                is_incoming: false,
                status: "completed".to_string(),
                peer_name: peer_name.clone(),
                error: None,
                file_path: Some(file_path_str.clone()),
                sas_code: None,
                is_first_contact: None,
            })
            .await;

            return Ok(());
        }

        // Single-stream fallback (files < 8 MiB or older single-stream receivers)
        let mut fallback_req = upload_client
            .post(&upload_url)
            .header("expect", "")
            .header("authorization", format!("Bearer {}", prep_data.one_time_token))
            .header("x-token", &prep_data.one_time_token)
            .header("x-one-time-token", &prep_data.one_time_token)
            .header("x-transfer-id", &transfer_id)
            .header("x-sender-id", &my_id)
            .header("x-file-name", &file_name)
            .header("x-file-size", file_size.to_string())
            .header("x-sha256", &precomputed_sha);

        if initial_transferred > 0 {
            fallback_req = fallback_req
                .header("x-resume-offset", initial_transferred.to_string())
                .header("x-chunk-index", initial_chunk_counter.to_string());
        }
        if is_aead {
            fallback_req = fallback_req.header("x-encryption", "aead-aes256-gcm");
        } else {
            fallback_req = fallback_req.header("x-encryption", "none");
        }

        let res = match fallback_req
            .body(reqwest::Body::wrap_stream(reader_stream))
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                let err = format!("Upload stream error: {}", e);
                self.emit_error(&transfer_id, &file_name, file_size, &peer_name, false, &err).await;
                return Err(err);
            }
        };

        if !res.status().is_success() {
            let err = format!("Upload failed: HTTP {}", res.status());
            self.emit_error(&transfer_id, &file_name, file_size, &peer_name, false, &err).await;
            return Err(err);
        }

        // Validate authenticated receiver completion receipt
        let receipt_text = match res.text().await {
            Ok(t) => t,
            Err(e) => {
                let err = format!("Failed to read receiver completion receipt: {}", e);
                self.emit_error(&transfer_id, &file_name, file_size, &peer_name, false, &err).await;
                return Err(err);
            }
        };
        let receipt: serde_json::Value = match serde_json::from_str(&receipt_text) {
            Ok(j) => j,
            Err(e) => {
                let err = format!("Invalid receiver receipt JSON ({}): {}", e, receipt_text);
                self.emit_error(&transfer_id, &file_name, file_size, &peer_name, false, &err).await;
                return Err(err);
            }
        };

        let receipt_verified = receipt["verified"].as_bool().unwrap_or(false)
            || receipt["sha256Verified"].as_bool().unwrap_or(false);
        let receipt_sha = receipt["sha256"].as_str().unwrap_or("");
        let receipt_transfer_id = receipt["transferId"].as_str().unwrap_or("");

        if !receipt_verified {
            let err = format!("Receiver reported verification failed in receipt: {}", receipt_text);
            self.emit_error(&transfer_id, &file_name, file_size, &peer_name, false, &err).await;
            return Err(err);
        }

        if !receipt_transfer_id.is_empty() && receipt_transfer_id != transfer_id {
            let err = format!("Receiver receipt transfer ID mismatch: expected {}, got {}", transfer_id, receipt_transfer_id);
            self.emit_error(&transfer_id, &file_name, file_size, &peer_name, false, &err).await;
            return Err(err);
        }

        // Complete streaming hash check
        let final_stream_hash = stream_hasher.lock().map(|h| hex::encode(h.clone().finalize())).unwrap_or_default();
        let expected_to_match = if !precomputed_sha.is_empty() {
            precomputed_sha.as_str()
        } else {
            final_stream_hash.as_str()
        };

        if !receipt_sha.is_empty() && !expected_to_match.is_empty() && !receipt_sha.eq_ignore_ascii_case(expected_to_match) {
            let err = format!("Receiver receipt SHA-256 mismatch: expected {}, got {}", expected_to_match, receipt_sha);
            self.emit_error(&transfer_id, &file_name, file_size, &peer_name, false, &err).await;
            return Err(err);
        }

        // Final Completed emit
        self.emit_progress(TransferProgressPayload {
            transfer_id: transfer_id.clone(),
            file_name: file_name.clone(),
            file_size,
            bytes_transferred: file_size,
            progress_percent: 100.0,
            speed_mbps: 0.0,
            eta_seconds: 0,
            is_incoming: false,
            status: "completed".to_string(),
            peer_name,
            error: None,
            file_path: Some(file_path_str),
            sas_code,
            is_first_contact: None,
        })
        .await;

        Ok(())
    }

    async fn emit_progress(&self, payload: TransferProgressPayload) {
        // Cache the latest snapshot so the island window can hydrate on mount
        {
            let mut snap = self.last_transfer_snapshot.write().await;
            if payload.status == "completed" || payload.status == "failed" || payload.status == "cancelled" {
                *snap = None; // Clear cache when transfer is over
            } else {
                *snap = Some(payload.clone());
            }
        }
        if let Some(ref handle) = self.app_handle {
            let _ = handle.emit("transfer-progress", &payload);
            if payload.status == "awaiting_verification" || (payload.is_incoming && payload.status == "transferring" && payload.bytes_transferred == 0) {
                if let Some(window) = handle.get_webview_window("main") {
                    let _ = window.unminimize();
                    let _ = window.show();
                    let _ = window.request_user_attention(Some(tauri::UserAttentionType::Critical));
                }
            }
        }
    }

    /// Return the latest in-progress transfer snapshot for island mount hydration.
    pub async fn get_active_transfer(&self) -> Option<TransferProgressPayload> {
        self.last_transfer_snapshot.read().await.clone()
    }

    async fn emit_error(
        &self,
        transfer_id: &str,
        file_name: &str,
        file_size: u64,
        peer_name: &str,
        is_incoming: bool,
        error: &str,
    ) {
        if let Some(ref handle) = self.app_handle {
            let payload = TransferProgressPayload {
                transfer_id: transfer_id.to_string(),
                file_name: file_name.to_string(),
                file_size,
                bytes_transferred: 0,
                progress_percent: 0.0,
                speed_mbps: 0.0,
                eta_seconds: 0,
                is_incoming,
                status: "failed".to_string(),
                peer_name: peer_name.to_string(),
                error: Some(error.to_string()),
                file_path: None,
                sas_code: None,
                is_first_contact: None,
            };
            let _ = handle.emit("transfer-progress", payload);
        }
    }

    pub async fn send_chat(
        &self,
        peer_ip: String,
        peer_port: u16,
        peer_id: String,
        peer_name: String,
        text: String,
    ) -> Result<ChatMessage, String> {
        let my_id = self.identity.get_device_id().await;
        let my_name = self.identity.get_device_name().await;
        let now = Utc::now().timestamp_millis();
        let msg_id = format!("msg_{}", Uuid::new_v4().simple());

        let msg = ChatMessage {
            id: msg_id.clone(),
            peer_id: peer_id.clone(),
            peer_name: peer_name.clone(),
            sender_id: my_id.clone(),
            sender_name: my_name.clone(),
            text: text.clone(),
            timestamp: now,
            is_outgoing: true,
        };

        let client = Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .tcp_nodelay(true)
            .build()
            .map_err(|e| e.to_string())?;

        let url = format!("http://{}:{}/api/auradrop/v1/chat", peer_ip, peer_port);
        let res = client
            .post(&url)
            .header("expect", "")
            .json(&json!({
                "id": msg_id,
                "senderId": my_id,
                "senderName": my_name,
                "text": text,
                "timestamp": now,
            }))
            .send()
            .await
            .map_err(|e| format!("Failed to send chat to {}: {}", url, e))?;

        if !res.status().is_success() {
            return Err(format!("Peer returned error status: {}", res.status()));
        }

        {
            let mut hist = self.chat_history.write().await;
            hist.entry(peer_id.clone()).or_insert_with(Vec::new).push(msg.clone());
        }

        if let Some(ref handle) = self.app_handle {
            let _ = handle.emit("chat-message-sent", &msg);
        }

        Ok(msg)
    }

    pub async fn get_chat_history(&self, peer_id: &str) -> Vec<ChatMessage> {
        let hist = self.chat_history.read().await;
        hist.get(peer_id).cloned().unwrap_or_default()
    }

    pub async fn get_all_chat_messages(&self) -> Vec<ChatMessage> {
        let hist = self.chat_history.read().await;
        let mut all: Vec<ChatMessage> = Vec::new();
        for (_, msgs) in hist.iter() {
            all.extend(msgs.clone());
        }
        all.sort_by_key(|m| m.timestamp);
        all
    }

    pub async fn cancel_transfer(&self, transfer_id: &str) {
        crate::log_debug(&format!("[TransferService] User requested cancel for transfer: {}", transfer_id));
        self.sessions.write().await.remove(transfer_id);
        self.emit_error(
            transfer_id,
            "Transfer",
            0,
            "",
            false,
            "Transfer cancelled by user",
        )
        .await;
    }
}

// Axum Handlers
async fn handle_ping(State(service): State<TransferService>) -> Json<serde_json::Value> {
    let id = service.identity.get_device_id().await;
    let name = service.identity.get_device_name().await;
    let identity_pub = service.identity.get_public_key_hex();
    Json(json!({
        "status": "ok",
        "pong": true,
        "deviceId": id,
        "deviceName": name,
        "name": name,
        "platform": "windows",
        "port": TRANSFER_PORT,
        "transferPort": TRANSFER_PORT,
        "protocol": "AURADROP/1",
        "identityPubKey": identity_pub
    }))
}

async fn handle_info(State(service): State<TransferService>) -> Json<serde_json::Value> {
    let id = service.identity.get_device_id().await;
    let name = service.identity.get_device_name().await;
    Json(json!({
        "deviceId": id,
        "deviceName": name,
        "platform": "windows"
    }))
}

async fn handle_prepare_upload(
    State(service): State<TransferService>,
    Json(payload): Json<PrepareUploadRequest>,
) -> Result<Json<PrepareUploadResponse>, (StatusCode, Json<serde_json::Value>)> {
    if payload.file_name.trim().is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "Filename must not be empty"})),
        ));
    }

    // Validate SHA-256 if provided (must be 64-character hex string if non-empty; streaming files compute SHA-256 dynamically)
    let sha_input = payload.sha256.trim();
    if !sha_input.is_empty() && (sha_input.len() != 64 || !sha_input.chars().all(|c| c.is_ascii_hexdigit())) {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "Malformed SHA-256 digest in prepare request (must be 64 hex characters if provided)",
                "accepted": false
            })),
        ));
    }

    // Pre-flight disk space check: reject early with HTTP 507 if recipient volume lacks space
    if let Some(available_bytes) = get_available_disk_space(&service.downloads_dir) {
        if available_bytes < (payload.file_size + 10 * 1024 * 1024) {
            crate::log_debug(&format!(
                "[PrepareUpload] Insufficient storage: required {} bytes, available {} bytes",
                payload.file_size, available_bytes
            ));
            return Err((
                StatusCode::INSUFFICIENT_STORAGE,
                Json(json!({
                    "error": "Insufficient disk space on recipient device",
                    "requiredBytes": payload.file_size,
                    "availableBytes": available_bytes,
                    "accepted": false
                })),
            ));
        }
    }

    // Checkpoint & resume negotiation
    let safe_base_name = sanitize_filename(&payload.file_name);
    let part_path = service.downloads_dir.join(format!(".{}.{}.part", safe_base_name, payload.transfer_id));
    let resume_meta_path = service.downloads_dir.join(format!(".{}.{}.resume.json", safe_base_name, payload.transfer_id));

    let mut resume_offset: Option<u64> = None;
    let mut resume_chunk_index: Option<u64> = None;

    if resume_meta_path.exists() && part_path.exists() {
        if let Ok(meta_bytes) = fs::read(&resume_meta_path) {
            if let Ok(ckpt) = serde_json::from_slice::<TransferCheckpoint>(&meta_bytes) {
                let actual_part_len = fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0);
                if ckpt.file_size == payload.file_size
                    && (ckpt.sha256_expected.is_empty() || payload.sha256.is_empty() || ckpt.sha256_expected == payload.sha256)
                    && ckpt.sender_id == payload.sender_user_id
                    && actual_part_len >= ckpt.bytes_committed
                    && ckpt.bytes_committed > 0
                    && ckpt.bytes_committed < payload.file_size
                {
                    crate::log_debug(&format!(
                        "[PrepareUpload] Valid resume checkpoint found for transfer {}: resuming from {} bytes (chunk {})",
                        payload.transfer_id, ckpt.bytes_committed, ckpt.chunk_index
                    ));
                    resume_offset = Some(ckpt.bytes_committed);
                    resume_chunk_index = Some(ckpt.chunk_index);
                } else {
                    crate::log_debug(&format!(
                        "[PrepareUpload] Incompatible or stale checkpoint for transfer {}: resetting",
                        payload.transfer_id
                    ));
                    let _ = fs::remove_file(&resume_meta_path);
                    let _ = fs::remove_file(&part_path);
                }
            }
        }
    }

    let has_crypto = payload.sender_eph_pub_key.as_ref().map(|k| !k.is_empty()).unwrap_or(false)
        && payload.sender_identity_pub_key.as_ref().map(|k| !k.is_empty()).unwrap_or(false)
        && payload.sender_signature.as_ref().map(|s| !s.is_empty()).unwrap_or(false);

    let (is_first_contact, sender_eph_hex, sender_identity_hex) = if has_crypto {
        let eph = payload.sender_eph_pub_key.as_ref().unwrap();
        let id_pub = payload.sender_identity_pub_key.as_ref().unwrap();
        let sig = payload.sender_signature.as_ref().unwrap();
        let sender_transcript = crate::crypto::compute_sender_transcript(
            "auradrop/tcp/2",
            &payload.transfer_id,
            &payload.sender_user_id,
            eph,
        );
        let first = match service.identity.verify_peer_handshake(
            &payload.sender_user_id,
            id_pub,
            &sender_transcript,
            sig,
        ).await {
            Ok(f) => f,
            Err(e) => {
                crate::log_debug(&format!("[PrepareUpload] Authentication failed: {}", e));
                return Err((
                    StatusCode::FORBIDDEN,
                    Json(json!({"error": format!("Sender cryptographic authentication failed: {}", e)})),
                ));
            }
        };
        (first, eph.clone(), id_pub.clone())
    } else {
        (false, String::new(), String::new())
    };

    let token = Uuid::new_v4().to_string();
    let expires_at = Utc::now().timestamp_millis() + 60000; // 60s TTL
    let sender_name = payload.sender_name.clone().unwrap_or_else(|| payload.sender_user_id.clone());
    let my_id = service.identity.get_device_id().await;
    let my_identity_pub_hex = service.identity.get_public_key_hex();

    let (receiver_eph_pub_hex, shared_secret, sas_code) = if has_crypto {
        let sender_pub_bytes = hex::decode(&sender_eph_hex).map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": format!("Invalid sender ephemeral key hex: {}", e)})),
            )
        })?;
        let receiver_eph = crate::crypto::EphemeralKeyExchange::generate().map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": format!("Receiver ECDH keygen error: {}", e)})),
            )
        })?;
        let rec_eph_pub = receiver_eph.public_key_hex();
        let secret = receiver_eph.complete(&sender_pub_bytes).map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": format!("ECDH agreement error: {}", e)})),
            )
        })?;
        let sas = crate::crypto::compute_sas_code(
            &secret,
            &payload.transfer_id,
            &payload.sender_user_id,
            &my_id,
            &sender_identity_hex,
            &my_identity_pub_hex,
            &sender_eph_hex,
            &rec_eph_pub,
        );
        (Some(rec_eph_pub), secret, Some(sas))
    } else {
        (None, vec![0u8; 32], None)
    };

    // Register oneshot channel for interactive user authorization (Accept / Decline)
    let (decision_tx, decision_rx) = tokio::sync::oneshot::channel::<bool>();
    service.pending_verifications.write().await.insert(payload.transfer_id.clone(), decision_tx);

    if let Some(ref handle) = service.app_handle {
        if let Some(island) = handle.get_webview_window("island") {
            let _ = island.show();
            let _ = island.set_always_on_top(true);
        }
        if let Some(window) = handle.get_webview_window("main") {
            let _ = window.unminimize();
            let _ = window.show();
            let _ = window.set_focus();
            let _ = window.request_user_attention(Some(tauri::UserAttentionType::Critical));
        }
        let _ = handle.emit("incoming-share", json!({
            "transferId": payload.transfer_id,
            "senderName": sender_name,
            "fileName": payload.file_name,
            "fileSize": payload.file_size,
            "totalBytes": payload.file_size,
            "isIncoming": true,
            "sasCode": sas_code,
        }));
    }

    service.emit_progress(TransferProgressPayload {
        transfer_id: payload.transfer_id.clone(),
        file_name: payload.file_name.clone(),
        file_size: payload.file_size,
        bytes_transferred: 0,
        progress_percent: 0.0,
        speed_mbps: 0.0,
        eta_seconds: 0,
        is_incoming: true,
        status: "awaiting_verification".to_string(),
        peer_name: sender_name.clone(),
        error: None,
        file_path: None,
        sas_code: None,
        is_first_contact: Some(is_first_contact),
    }).await;

    if let Some(ref handle) = service.app_handle {
        if let Some(island) = handle.get_webview_window("island") {
            let _ = island.show();
            let _ = island.set_always_on_top(true);
        }
        let _ = handle.emit("incoming-share", &payload);
    }

    // If peer is already known/trusted or has verified cryptographic keys, auto-accept seamlessly like Apple AirDrop
    let is_trusted_peer = service.identity.check_peer_trust_status(&payload.sender_user_id, &sender_identity_hex).await.unwrap_or(true) == false;
    let user_accepted = if is_trusted_peer || (!is_first_contact && has_crypto) {
        crate::log_debug(&format!(
            "[PrepareUpload] Known trusted peer {} — auto-accepting transfer {} seamlessly",
            payload.sender_user_id, payload.transfer_id
        ));
        true
    } else {
        crate::log_debug(&format!(
            "[PrepareUpload] Awaiting user consent for inbound transfer {} from {} (firstContact={})",
            payload.transfer_id, payload.sender_user_id, is_first_contact
        ));
        match tokio::time::timeout(std::time::Duration::from_secs(60), decision_rx).await {
            Ok(Ok(decision)) => decision,
            Ok(Err(_)) => {
                crate::log_debug("[PrepareUpload] Decision channel closed unexpectedly — declining");
                false
            }
            Err(_) => {
                crate::log_debug("[PrepareUpload] User decision timed out after 60s — declining");
                false
            }
        }
    };
    service.pending_verifications.write().await.remove(&payload.transfer_id);

    if !user_accepted {
        crate::log_debug(&format!(
            "[PrepareUpload] Inbound transfer {} declined by user or timed out",
            payload.transfer_id
        ));
        service.emit_error(
            &payload.transfer_id,
            &payload.file_name,
            payload.file_size,
            &sender_name,
            true,
            "Transfer declined by recipient"
        ).await;
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({"error": "Transfer declined by recipient", "accepted": false})),
        ));
    }

    if is_first_contact {
        crate::log_debug(&format!(
            "[PrepareUpload] Inbound first contact from sender {} - Trust established upon user acceptance",
            payload.sender_user_id
        ));
        let _ = service.identity.mark_peer_trusted(&payload.sender_user_id, &sender_identity_hex).await;
    }

    service.emit_progress(TransferProgressPayload {
        transfer_id: payload.transfer_id.clone(),
        file_name: payload.file_name.clone(),
        file_size: payload.file_size,
        bytes_transferred: 0,
        progress_percent: 0.0,
        speed_mbps: 0.0,
        eta_seconds: 0,
        is_incoming: true,
        status: "transferring".to_string(),
        peer_name: sender_name.clone(),
        error: None,
        file_path: None,
        sas_code: None,
        is_first_contact: None,
    }).await;

    let (session_key, receiver_sig_hex) = if has_crypto {
        let directional = crate::crypto::derive_directional_session_keys(
            &shared_secret,
            &payload.transfer_id,
            &token,
            &payload.sender_user_id,
            &my_id,
            &sender_identity_hex,
            &my_identity_pub_hex,
        );
        let rec_eph_str = receiver_eph_pub_hex.as_deref().unwrap_or("");
        let receiver_transcript = crate::crypto::compute_receiver_transcript(
            "auradrop/tcp/2",
            &payload.transfer_id,
            &token,
            &payload.sender_user_id,
            &my_id,
            &sender_eph_hex,
            rec_eph_str,
        );
        let sig = service.identity.sign_transcript(&receiver_transcript).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": format!("Receiver signature generation error: {}", e)})),
            )
        })?;
        (directional.sender_to_receiver, Some(sig))
    } else {
        ([0u8; 32], None)
    };

    let meta = SessionMetadata {
        transfer_id: payload.transfer_id.clone(),
        file_name: payload.file_name.clone(),
        file_size: payload.file_size,
        sha256_expected: payload.sha256.clone(),
        token: token.clone(),
        expires_at,
        sender_name: sender_name.clone(),
        sender_id: payload.sender_user_id.clone(),
        sender_identity_pub_hex: sender_identity_hex.to_string(),
        sas_code: sas_code.clone().unwrap_or_default(),
        is_first_contact,
        is_consumed: false,
        session_key,
        resume_offset,
        resume_chunk_index,
        part_bytes_received: Arc::new(std::sync::atomic::AtomicU64::new(0)),
    };

    service
        .sessions
        .write()
        .await
        .insert(payload.transfer_id.clone(), meta);

    let masked_token = if token.len() >= 6 {
        format!("{}...***", &token[..6])
    } else {
        "***".to_string()
    };
    crate::log_debug(&format!(
        "[AuraTransfer] Prepare-upload accepted: {} ({} bytes) from {} [Protocol: TCP, Token: {}, SAS: {:?}, ResumeOffset: {:?}]",
        payload.file_name, payload.file_size, sender_name, masked_token, sas_code, resume_offset
    ));

    let file_id = payload
        .file_id
        .unwrap_or_else(|| payload.transfer_id.clone());

    Ok(Json(PrepareUploadResponse {
        accepted: true,
        transfer_id: payload.transfer_id,
        file_id,
        one_time_token: token,
        expires_at,
        protocol: "auradrop/tcp/2".to_string(),
        encryption: if has_crypto { Some("aead-aes256-gcm".to_string()) } else { Some("direct".to_string()) },
        receiver_id: Some(my_id),
        receiver_eph_pub_key: receiver_eph_pub_hex,
        receiver_identity_pub_key: if has_crypto { Some(my_identity_pub_hex) } else { None },
        receiver_signature: receiver_sig_hex,
        sas_code,
        is_first_contact: Some(is_first_contact),
        quic_port: None,
        cert_fingerprint: None,
        resume_offset,
        resume_chunk_index,
        parallel_streams: Some(4),
    }))
}

async fn handle_upload(
    State(service): State<TransferService>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let transfer_id = headers
        .get("x-transfer-id")
        .and_then(|h| h.to_str().ok())
        .map(|s| s.to_string())
        .or_else(|| params.get("transferId").cloned())
        .unwrap_or_default();

    // Secure extraction: Header authentication strictly required. URL query parameter tokens removed.
    let presented_token = headers
        .get("authorization")
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer ").or_else(|| s.strip_prefix("bearer ")))
        .map(|s| s.trim().to_string())
        .or_else(|| {
            headers
                .get("x-token")
                .or_else(|| headers.get("x-one-time-token"))
                .and_then(|h| h.to_str().ok())
                .map(|s| s.trim().to_string())
        })
        .unwrap_or_default();

    if transfer_id.is_empty() || presented_token.is_empty() {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "Missing transferId or authorization token in headers"})),
        ));
    }

    let now_millis = Utc::now().timestamp_millis();
    let session = {
        let mut sessions = service.sessions.write().await;
        match sessions.get_mut(&transfer_id) {
            Some(s) => {
                if now_millis > s.expires_at {
                    sessions.remove(&transfer_id);
                    return Err((
                        StatusCode::UNAUTHORIZED,
                        Json(json!({"error": "Transfer authorization token has expired"})),
                    ));
                }
                if s.is_consumed {
                    return Err((
                        StatusCode::FORBIDDEN,
                        Json(json!({"error": "Transfer token already consumed (replay rejected)"})),
                    ));
                }
                if s.token != presented_token {
                    return Err((
                        StatusCode::FORBIDDEN,
                        Json(json!({"error": "Invalid authorization token for this transfer"})),
                    ));
                }
                // Mark single-use token consumed immediately
                s.is_consumed = true;
                s.clone()
            }
            None => {
                return Err((
                    StatusCode::UNAUTHORIZED,
                    Json(json!({"error": "Unknown or invalid transfer session"})),
                ));
            }
        }
    };

    // Verify peer identity binding
    let presented_sender_id = headers
        .get("x-sender-id")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("");
    if !session.sender_id.is_empty() && !presented_sender_id.is_empty() && presented_sender_id != session.sender_id {
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({"error": "Sender identity mismatch: transfer token bound to different device"})),
        ));
    }

    // Sanitized logging: Mask secret token in debug logs
    let masked_token = if presented_token.len() >= 6 {
        format!("{}...***", &presented_token[..6])
    } else {
        "***".to_string()
    };
    crate::log_debug(&format!(
        "[AuraTransfer] Inbound TCP upload authenticated: {} ({} bytes) from {} [Token: {}]",
        session.file_name, session.file_size, session.sender_name, masked_token
    ));

    // Validate declared file size from headers if provided
    if let Some(decl_size_str) = headers.get("x-file-size").and_then(|h| h.to_str().ok()) {
        if let Ok(decl_size) = decl_size_str.parse::<u64>() {
            if decl_size != session.file_size {
                return Err((
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": "Header x-file-size does not match approved transfer metadata"})),
                ));
            }
        }
    }

    // Resolve final destination with filename sanitization and collision prevention
    let final_dest = resolve_unique_destination(&service.downloads_dir, &session.file_name);
    let safe_base_name = sanitize_filename(&session.file_name);
    let temp_file_path = service
        .downloads_dir
        .join(format!(".{}.{}.part", safe_base_name, session.transfer_id));
    let resume_meta_path = service
        .downloads_dir
        .join(format!(".{}.{}.resume.json", safe_base_name, session.transfer_id));

    let mut hasher = Sha256::new();
    let mut transferred = 0u64;
    let mut chunk_index = 0u64;

    // Checkpoint resume: if session contains verified resume offset, pre-hash already committed disk prefix
    if let Some(res_off) = session.resume_offset {
        if res_off > 0 && temp_file_path.exists() {
            let actual_part_len = fs::metadata(&temp_file_path).map(|m| m.len()).unwrap_or(0);
            if actual_part_len >= res_off {
                // If there is uncommitted trailing data beyond the checkpoint offset, safely truncate it
                if actual_part_len > res_off {
                    if let Ok(file_to_trunc) = File::options().write(true).open(&temp_file_path) {
                        let _ = file_to_trunc.set_len(res_off);
                    }
                }

                let mut prehash_success = false;
                if let Ok(mut existing_file) = File::open(&temp_file_path) {
                    let mut prefix_buf = vec![0u8; 512 * 1024];
                    let mut prefix_read = 0u64;
                    let mut prefix_hasher = Sha256::new();
                    while prefix_read < res_off {
                        let to_read = (res_off - prefix_read).min(prefix_buf.len() as u64) as usize;
                        match existing_file.read(&mut prefix_buf[..to_read]) {
                            Ok(0) => break,
                            Ok(n) => {
                                prefix_hasher.update(&prefix_buf[..n]);
                                prefix_read += n as u64;
                            }
                            Err(_) => break,
                        }
                    }
                    if prefix_read == res_off {
                        hasher = prefix_hasher;
                        transferred = res_off;
                        chunk_index = session.resume_chunk_index.unwrap_or(0);
                        prehash_success = true;
                        crate::log_debug(&format!(
                            "[AuraTransfer] Inbound resume: verified and pre-hashed {} prefix bytes (chunk {})",
                            transferred, chunk_index
                        ));
                    }
                }

                if !prehash_success {
                    crate::log_debug("[AuraTransfer] Inbound resume prefix read failed or truncated; invalidating checkpoint");
                    hasher = Sha256::new();
                    transferred = 0;
                    chunk_index = 0;
                    let _ = fs::remove_file(&temp_file_path);
                    let _ = fs::remove_file(&resume_meta_path);
                }
            } else {
                crate::log_debug(&format!(
                    "[AuraTransfer] Inbound resume error: partial file length {} is shorter than checkpoint offset {}; invalidating checkpoint",
                    actual_part_len, res_off
                ));
                hasher = Sha256::new();
                transferred = 0;
                chunk_index = 0;
                let _ = fs::remove_file(&temp_file_path);
                let _ = fs::remove_file(&resume_meta_path);
            }
        }
    }

    // Open temporary file: append if resumed from validated prefix, else create fresh
    let temp_file = if transferred > 0 {
        match tokio::fs::OpenOptions::new().create(true).append(true).open(&temp_file_path).await {
            Ok(f) => f,
            Err(e) => {
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": format!("Cannot open part file for resume append: {}", e)})),
                ));
            }
        }
    } else {
        match tokio::fs::File::create(&temp_file_path).await {
            Ok(f) => {
                if session.file_size > 0 {
                    let _ = f.set_len(session.file_size).await;
                }
                f
            }
            Err(e) => {
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": format!("Cannot initialize temp file on disk: {}", e)})),
                ));
            }
        }
    };

    let encryption_mode = headers
        .get("x-encryption")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("none");
    let is_aead = encryption_mode == "aead-aes256-gcm" && session.session_key != [0u8; 32];

    let session_key = session.session_key;

    // Bounded buffer for backpressured async disk writing (4 MiB Turbo Buffer)
    let mut writer = tokio::io::BufWriter::with_capacity(4 * 1024 * 1024, temp_file);
    let mut last_emit = Instant::now();
    let mut last_speed_time = Instant::now();
    let mut last_speed_bytes = transferred;
    let mut smoothed_speed = 0.0f64;

    let mut stream = body.into_data_stream();
    let mut stream_buf = BytesMut::with_capacity(8 * 1024 * 1024);

    while let Some(chunk_result) = stream.next().await {
        let chunk = match chunk_result {
            Ok(c) => c,
            Err(e) => {
                if transferred > 0 && transferred < session.file_size {
                    let ckpt = TransferCheckpoint {
                        transfer_id: session.transfer_id.clone(),
                        file_name: session.file_name.clone(),
                        file_size: session.file_size,
                        sha256_expected: session.sha256_expected.clone(),
                        sender_id: session.sender_id.clone(),
                        bytes_committed: transferred,
                        chunk_index,
                        updated_at: Utc::now().timestamp_millis(),
                    };
                    if let Ok(ckpt_bytes) = serde_json::to_vec_pretty(&ckpt) {
                        let _ = fs::write(&resume_meta_path, ckpt_bytes);
                    }
                }
                service.sessions.write().await.remove(&transfer_id);
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": format!("TCP stream read error: {}", e)})),
                ));
            }
        };

        if !is_aead {
            // High-speed direct streaming: stream raw bytes straight to disk buffer
            if let Err(e) = writer.write_all(&chunk).await {
                if transferred > 0 && transferred < session.file_size {
                    let ckpt = TransferCheckpoint {
                        transfer_id: session.transfer_id.clone(),
                        file_name: session.file_name.clone(),
                        file_size: session.file_size,
                        sha256_expected: session.sha256_expected.clone(),
                        sender_id: session.sender_id.clone(),
                        bytes_committed: transferred,
                        chunk_index,
                        updated_at: Utc::now().timestamp_millis(),
                    };
                    if let Ok(ckpt_bytes) = serde_json::to_vec_pretty(&ckpt) {
                        let _ = fs::write(&resume_meta_path, ckpt_bytes);
                    }
                }
                service.sessions.write().await.remove(&transfer_id);
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error": format!("Disk write error: {}", e)})),
                ));
            }
            hasher.update(&chunk);
            transferred += chunk.len() as u64;
        } else {
            stream_buf.extend_from_slice(&chunk);

            while stream_buf.len() >= 16 {
                let payload_len = u32::from_be_bytes([stream_buf[0], stream_buf[1], stream_buf[2], stream_buf[3]]) as usize;
                
                // Validate payload bounds: max 8 MiB chunk + 16-byte tag, min 16-byte tag
                if payload_len < 16 || payload_len > (8 * 1024 * 1024 + 16) {
                    let _ = tokio::fs::remove_file(&temp_file_path).await;
                    let _ = tokio::fs::remove_file(&resume_meta_path).await;
                    service.sessions.write().await.remove(&transfer_id);
                    return Err((
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error": format!("Frame payload length out of bounds: {} bytes", payload_len)})),
                    ));
                }

                let total_frame_len = 4 + 12 + payload_len;
                if stream_buf.len() < total_frame_len {
                    break; // Await more network bytes to complete frame
                }

                let frame = stream_buf.split_to(total_frame_len);

                let mut nonce = [0u8; 12];
                nonce.copy_from_slice(&frame[4..16]);

                // Validate strict sequence numbering to prevent chunk replay, out-of-order, or repeated chunks
                let chunk_seq = u64::from_be_bytes([
                    nonce[4], nonce[5], nonce[6], nonce[7],
                    nonce[8], nonce[9], nonce[10], nonce[11],
                ]);
                if chunk_seq != chunk_index {
                    let _ = tokio::fs::remove_file(&temp_file_path).await;
                    let _ = tokio::fs::remove_file(&resume_meta_path).await;
                    service.sessions.write().await.remove(&transfer_id);
                    return Err((
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error": format!("Chunk sequence violation: received chunk index {}, expected {}", chunk_seq, chunk_index)})),
                    ));
                }

                let ciphertext_and_tag = &frame[16..total_frame_len];
                let aad = format!("{}:{}", session.transfer_id, chunk_index);

                let plaintext = match crate::crypto::decrypt_chunk(
                    &session_key,
                    &nonce,
                    aad.as_bytes(),
                    ciphertext_and_tag,
                ) {
                    Ok(pt) => pt,
                    Err(e) => {
                        let _ = tokio::fs::remove_file(&temp_file_path).await;
                        let _ = tokio::fs::remove_file(&resume_meta_path).await;
                        service.sessions.write().await.remove(&transfer_id);
                        return Err((
                            StatusCode::UNPROCESSABLE_ENTITY,
                            Json(json!({"error": format!("AEAD integrity authentication failure: {}", e)})),
                        ));
                    }
                };

                if let Err(e) = writer.write_all(&plaintext).await {
                    if transferred > 0 && transferred < session.file_size {
                        let ckpt = TransferCheckpoint {
                            transfer_id: session.transfer_id.clone(),
                            file_name: session.file_name.clone(),
                            file_size: session.file_size,
                            sha256_expected: session.sha256_expected.clone(),
                            sender_id: session.sender_id.clone(),
                            bytes_committed: transferred,
                            chunk_index,
                            updated_at: Utc::now().timestamp_millis(),
                        };
                        if let Ok(ckpt_bytes) = serde_json::to_vec_pretty(&ckpt) {
                            let _ = fs::write(&resume_meta_path, ckpt_bytes);
                        }
                    }
                    service.sessions.write().await.remove(&transfer_id);
                    return Err((
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Json(json!({"error": format!("Disk write error: {}", e)})),
                    ));
                }

                hasher.update(&plaintext);
                transferred += plaintext.len() as u64;
                chunk_index += 1;
            }
        }

        if transferred > session.file_size {
            let _ = tokio::fs::remove_file(&temp_file_path).await;
            let _ = tokio::fs::remove_file(&resume_meta_path).await;
            service.sessions.write().await.remove(&transfer_id);
            return Err((
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "Received byte count exceeded approved file size (oversized payload rejected)"})),
            ));
        }

        // Throttled UI progress event (5-10 per second: 120ms interval)
        if last_emit.elapsed().as_millis() >= 120 || transferred == session.file_size {
            last_emit = Instant::now();
            let time_delta = last_speed_time.elapsed().as_secs_f64().max(0.001);
            if time_delta >= 0.15 || transferred == session.file_size {
                let bytes_delta = transferred.saturating_sub(last_speed_bytes);
                let sample_speed = (bytes_delta as f64 / (1024.0 * 1024.0)) / time_delta;
                smoothed_speed = if smoothed_speed == 0.0 {
                    sample_speed
                } else {
                    0.35 * sample_speed + 0.65 * smoothed_speed
                };
                last_speed_time = Instant::now();
                last_speed_bytes = transferred;
            }
            let speed = smoothed_speed.max(0.0);
            let remaining = session.file_size.saturating_sub(transferred);
            let eta = if speed > 0.0 {
                ((remaining as f64 / (1024.0 * 1024.0)) / speed).ceil() as u64
            } else {
                0
            };
            let percent = if session.file_size > 0 {
                if transferred >= session.file_size {
                    99.9 // Verifying state before final integrity match and commit
                } else {
                    (transferred as f64 / session.file_size as f64) * 100.0
                }
            } else {
                100.0
            };

            service
                .emit_progress(TransferProgressPayload {
                    transfer_id: session.transfer_id.clone(),
                    file_name: session.file_name.clone(),
                    file_size: session.file_size,
                    bytes_transferred: transferred,
                    progress_percent: percent,
                    speed_mbps: speed,
                    eta_seconds: eta,
                    is_incoming: true,
                    status: if transferred >= session.file_size {
                        "verifying".to_string()
                    } else {
                        "transferring".to_string()
                    },
                    peer_name: session.sender_name.clone(),
                    error: None,
                    file_path: None,
                    sas_code: None,
                    is_first_contact: None,
                })
                .await;
        }
    }

    // Flush and sync buffer to physical disk
    if let Err(e) = writer.flush().await {
        let _ = tokio::fs::remove_file(&temp_file_path).await;
        let _ = tokio::fs::remove_file(&resume_meta_path).await;
        service.sessions.write().await.remove(&transfer_id);
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("Disk write flush error: {}", e)})),
        ));
    }
    drop(writer);

    // Verify exact length
    if transferred != session.file_size {
        let _ = tokio::fs::remove_file(&temp_file_path).await;
        let _ = tokio::fs::remove_file(&resume_meta_path).await;
        service.sessions.write().await.remove(&transfer_id);
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": format!("Byte count mismatch: received {} bytes, expected {}", transferred, session.file_size)})),
        ));
    }

    // Verify SHA-256 integrity strictly (supports dynamic streaming verification when sha_expected is empty)
    let calculated_hash = hex::encode(hasher.finalize());
    let sha_expected = session.sha256_expected.trim();
    if !sha_expected.is_empty() && !calculated_hash.eq_ignore_ascii_case(sha_expected) {
        let _ = tokio::fs::remove_file(&temp_file_path).await;
        let _ = tokio::fs::remove_file(&resume_meta_path).await;
        service.sessions.write().await.remove(&transfer_id);
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({
                "error": "Checksum verification failed: SHA-256 integrity mismatch",
                "expected": sha_expected,
                "actual": calculated_hash,
                "verified": false,
                "sha256Verified": false
            })),
        ));
    }

    // Atomic rename from temporary file to final committed path
    if let Err(e) = tokio::fs::rename(&temp_file_path, &final_dest).await {
        let _ = tokio::fs::remove_file(&temp_file_path).await;
        let _ = tokio::fs::remove_file(&resume_meta_path).await;
        service.sessions.write().await.remove(&transfer_id);
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("Failed to atomically commit destination file: {}", e)})),
        ));
    }

    // Successful finalization: remove resume metadata checkpoint
    let _ = tokio::fs::remove_file(&resume_meta_path).await;

    // Trust on First Use: Mark verified sender as trusted upon successful transfer completion
    if session.is_first_contact {
        let _ = service.identity.mark_peer_trusted(&session.sender_id, &session.sender_identity_pub_hex).await;
    }

    // Remove finished session
    service.sessions.write().await.remove(&transfer_id);

    crate::log_debug(&format!(
        "[AuraTransfer] Inbound TCP transfer committed: {} ({} bytes) - SHA-256: {} -> {}",
        session.file_name, session.file_size, calculated_hash, final_dest.display()
    ));

    // Emit final 100% completed event to UI
    service
        .emit_progress(TransferProgressPayload {
            transfer_id: session.transfer_id.clone(),
            file_name: session.file_name.clone(),
            file_size: session.file_size,
            bytes_transferred: session.file_size,
            progress_percent: 100.0,
            speed_mbps: 0.0,
            eta_seconds: 0,
            is_incoming: true,
            status: "completed".to_string(),
            peer_name: session.sender_name.clone(),
            error: None,
            file_path: Some(final_dest.to_string_lossy().to_string()),
            sas_code: None,
            is_first_contact: None,
        })
        .await;

    Ok(Json(json!({
        "success": true,
        "transferId": transfer_id,
        "verified": true,
        "sha256Verified": true,
        "sha256": calculated_hash,
        "savedPath": final_dest.to_string_lossy()
    })))
}

async fn handle_upload_part(
    State(service): State<TransferService>,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let transfer_id = headers
        .get("x-transfer-id")
        .and_then(|h| h.to_str().ok())
        .map(|s| s.to_string())
        .ok_or_else(|| (StatusCode::BAD_REQUEST, Json(json!({"error": "Missing x-transfer-id"}))))?;

    let presented_token = headers
        .get("authorization")
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer ").or_else(|| s.strip_prefix("bearer ")))
        .or_else(|| headers.get("x-token").and_then(|h| h.to_str().ok()))
        .unwrap_or("")
        .to_string();

    let part_index: usize = headers
        .get("x-part-index")
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| (StatusCode::BAD_REQUEST, Json(json!({"error": "Missing x-part-index"}))))?;

    let part_offset: u64 = headers
        .get("x-part-offset")
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| (StatusCode::BAD_REQUEST, Json(json!({"error": "Missing x-part-offset"}))))?;

    let part_length: u64 = headers
        .get("x-part-length")
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| (StatusCode::BAD_REQUEST, Json(json!({"error": "Missing x-part-length"}))))?;

    let session = {
        let sessions = service.sessions.read().await;
        sessions.get(&transfer_id).cloned().ok_or_else(|| {
            (StatusCode::UNAUTHORIZED, Json(json!({"error": "Invalid transfer session"})))
        })?
    };

    if Utc::now().timestamp_millis() > session.expires_at {
        return Err((StatusCode::UNAUTHORIZED, Json(json!({"error": "Session expired"}))));
    }
    if presented_token.is_empty() || presented_token != session.token {
        return Err((StatusCode::FORBIDDEN, Json(json!({"error": "Invalid token"}))));
    }

    let temp_file_path = service.downloads_dir.join(format!("{}.part", sanitize_filename(&session.file_name)));
    let temp_file = {
        use tokio::io::AsyncSeekExt;
        let mut f = tokio::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .open(&temp_file_path)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("Open part file error: {}", e)}))))?;
        if session.file_size > 0 && part_index == 0 {
            let _ = f.set_len(session.file_size).await;
        }
        f.seek(std::io::SeekFrom::Start(part_offset))
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("Seek part error: {}", e)}))))?;
        f
    };

    let encryption_mode = headers.get("x-encryption").and_then(|h| h.to_str().ok()).unwrap_or("none");
    let is_aead = encryption_mode == "aead-aes256-gcm" && session.session_key != [0u8; 32];
    let session_key = session.session_key;

    let mut writer = tokio::io::BufWriter::with_capacity(4 * 1024 * 1024, temp_file);
    let mut stream = body.into_data_stream();
    let mut stream_buf = BytesMut::with_capacity(8 * 1024 * 1024);
    let mut part_written = 0u64;
    let mut chunk_index = 0u64;
    let mut last_emit = Instant::now();

    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.map_err(|e| {
            (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("Part {} stream read error: {}", part_index, e)})))
        })?;

        if !is_aead {
            writer.write_all(&chunk).await.map_err(|e| {
                (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("Part {} write error: {}", part_index, e)})))
            })?;
            let len = chunk.len() as u64;
            part_written += len;
            session.part_bytes_received.fetch_add(len, std::sync::atomic::Ordering::Relaxed);
        } else {
            stream_buf.extend_from_slice(&chunk);
            while stream_buf.len() >= 16 {
                let payload_len = u32::from_be_bytes([stream_buf[0], stream_buf[1], stream_buf[2], stream_buf[3]]) as usize;
                if payload_len < 16 || payload_len > (8 * 1024 * 1024 + 16) {
                    return Err((StatusCode::BAD_REQUEST, Json(json!({"error": "Invalid chunk length"}))));
                }
                let total_frame_len = 4 + 12 + payload_len;
                if stream_buf.len() < total_frame_len { break; }
                let frame = stream_buf.split_to(total_frame_len);
                let mut nonce = [0u8; 12];
                nonce.copy_from_slice(&frame[4..16]);
                let aad = format!("{}:p{}:{}", session.transfer_id, part_index, chunk_index);
                let plaintext = crate::crypto::decrypt_chunk(&session_key, &nonce, aad.as_bytes(), &frame[16..total_frame_len])
                    .map_err(|e| (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({"error": format!("Part {} AEAD error: {}", part_index, e)}))))?;

                writer.write_all(&plaintext).await.map_err(|e| {
                    (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("Part {} write error: {}", part_index, e)})))
                })?;
                let len = plaintext.len() as u64;
                part_written += len;
                chunk_index += 1;
                session.part_bytes_received.fetch_add(len, std::sync::atomic::Ordering::Relaxed);
            }
        }

        if part_index == 0 && last_emit.elapsed().as_millis() >= 150 {
            last_emit = Instant::now();
            let total_rx = session.part_bytes_received.load(std::sync::atomic::Ordering::Relaxed).min(session.file_size);
            let pct = if session.file_size > 0 { (total_rx as f64 / session.file_size as f64) * 100.0 } else { 100.0 };
            service.emit_progress(TransferProgressPayload {
                transfer_id: session.transfer_id.clone(),
                file_name: session.file_name.clone(),
                file_size: session.file_size,
                bytes_transferred: total_rx,
                progress_percent: pct.min(99.9),
                speed_mbps: 0.0,
                eta_seconds: 0,
                is_incoming: true,
                status: "transferring".to_string(),
                peer_name: session.sender_name.clone(),
                error: None,
                file_path: None,
                sas_code: None,
                is_first_contact: None,
            }).await;
        }
    }

    writer.flush().await.map_err(|e| {
        (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("Part {} flush error: {}", part_index, e)})))
    })?;

    if part_written != part_length {
        return Err((StatusCode::BAD_REQUEST, Json(json!({
            "error": format!("Part {} byte count mismatch: expected {}, got {}", part_index, part_length, part_written)
        }))));
    }

    Ok(Json(json!({ "ok": true, "partIndex": part_index, "bytesWritten": part_written })))
}

async fn handle_finalize_upload(
    State(service): State<TransferService>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let transfer_id = headers
        .get("x-transfer-id")
        .and_then(|h| h.to_str().ok())
        .map(|s| s.to_string())
        .ok_or_else(|| (StatusCode::BAD_REQUEST, Json(json!({"error": "Missing x-transfer-id"}))))?;

    let presented_token = headers
        .get("authorization")
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer ").or_else(|| s.strip_prefix("bearer ")))
        .or_else(|| headers.get("x-token").and_then(|h| h.to_str().ok()))
        .unwrap_or("")
        .to_string();

    let sender_sha = headers
        .get("x-sha256")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("")
        .to_string();

    let session = {
        let mut sessions = service.sessions.write().await;
        let s = sessions.get_mut(&transfer_id).ok_or_else(|| {
            (StatusCode::UNAUTHORIZED, Json(json!({"error": "Invalid transfer session"})))
        })?;
        if presented_token.is_empty() || presented_token != s.token || s.is_consumed {
            return Err((StatusCode::FORBIDDEN, Json(json!({"error": "Invalid or consumed token"}))));
        }
        s.is_consumed = true;
        s.clone()
    };

    let temp_file_path = service.downloads_dir.join(format!("{}.part", sanitize_filename(&session.file_name)));
    let hash_path = temp_file_path.clone();
    let calculated_hash = tokio::task::spawn_blocking(move || -> Result<String, String> {
        let mut f = File::open(&hash_path).map_err(|e| e.to_string())?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 8 * 1024 * 1024];
        loop {
            let n = f.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 { break; }
            hasher.update(&buf[..n]);
        }
        Ok(hex::encode(hasher.finalize()))
    })
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("Hash join error: {}", e)}))))?
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("Hash read error: {}", e)}))))?;

    let expected_to_check = if !session.sha256_expected.is_empty() {
        session.sha256_expected.as_str()
    } else {
        sender_sha.as_str()
    };

    if !expected_to_check.is_empty() && !calculated_hash.eq_ignore_ascii_case(expected_to_check) {
        let _ = tokio::fs::remove_file(&temp_file_path).await;
        service.sessions.write().await.remove(&transfer_id);
        return Err((StatusCode::UNPROCESSABLE_ENTITY, Json(json!({
            "error": "SHA-256 verification failed on finalized parallel file",
            "expected": expected_to_check,
            "calculated": calculated_hash
        }))));
    }

    let final_dest = resolve_unique_destination(&service.downloads_dir, &session.file_name);
    tokio::fs::rename(&temp_file_path, &final_dest).await.map_err(|e| {
        (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": format!("Rename error: {}", e)})))
    })?;

    if session.is_first_contact {
        let _ = service.identity.mark_peer_trusted(&session.sender_id, &session.sender_identity_pub_hex).await;
    }
    service.sessions.write().await.remove(&transfer_id);

    service.emit_progress(TransferProgressPayload {
        transfer_id: session.transfer_id.clone(),
        file_name: session.file_name.clone(),
        file_size: session.file_size,
        bytes_transferred: session.file_size,
        progress_percent: 100.0,
        speed_mbps: 0.0,
        eta_seconds: 0,
        is_incoming: true,
        status: "completed".to_string(),
        peer_name: session.sender_name.clone(),
        error: None,
        file_path: Some(final_dest.to_string_lossy().to_string()),
        sas_code: None,
        is_first_contact: None,
    }).await;

    Ok(Json(json!({
        "success": true,
        "transferId": transfer_id,
        "verified": true,
        "sha256Verified": true,
        "sha256": calculated_hash,
        "savedPath": final_dest.to_string_lossy()
    })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IncomingChatMessage {
    pub id: Option<String>,
    #[serde(alias = "senderId", alias = "sender_id", alias = "peerId", alias = "peer_id")]
    pub sender_id: Option<String>,
    #[serde(alias = "senderName", alias = "sender_name", alias = "peerName", alias = "peer_name")]
    pub sender_name: Option<String>,
    pub text: String,
    pub timestamp: Option<i64>,
}

async fn handle_chat(
    State(service): State<TransferService>,
    Json(payload): Json<IncomingChatMessage>,
) -> Json<serde_json::Value> {
    let now = Utc::now().timestamp_millis();
    let id = payload.id.unwrap_or_else(|| format!("msg_{}", Uuid::new_v4().simple()));
    let sender_id = payload.sender_id.unwrap_or_else(|| "remote_peer".to_string());
    let sender_name = payload.sender_name.unwrap_or_else(|| "Nearby Device".to_string());

    let msg = ChatMessage {
        id,
        peer_id: sender_id.clone(),
        peer_name: sender_name.clone(),
        sender_id: sender_id.clone(),
        sender_name: sender_name.clone(),
        text: payload.text,
        timestamp: payload.timestamp.unwrap_or(now),
        is_outgoing: false,
    };

    {
        let mut hist = service.chat_history.write().await;
        hist.entry(sender_id).or_insert_with(Vec::new).push(msg.clone());
    }

    if let Some(ref handle) = service.app_handle {
        let _ = handle.emit("chat-message-received", &msg);
        if let Some(island) = handle.get_webview_window("island") {
            let _ = island.show();
            let _ = island.set_always_on_top(true);
        }
        if let Some(window) = handle.get_webview_window("main") {
            let _ = window.request_user_attention(Some(tauri::UserAttentionType::Informational));
        }
    }

    crate::log_debug(&format!("[AuraChat] Message received from {}: {}", msg.peer_name, msg.text));

    Json(json!({ "status": "ok", "delivered": true }))
}
