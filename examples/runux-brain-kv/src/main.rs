#![forbid(unsafe_code)]
//! `runux-brain-kv` — RunuX Single-Writer Capability-Gated Broker for `rusty-leveldb`.
//!
//! Solves the LevelDB `fs2` single-writer lock constraint across concurrent agents
//! (Claude Code, Antigravity `agy`, Hermes, OpenCode, `HiveMind`) by owning a single
//! `rusty_leveldb::AsyncDB` instance behind a `0600` Unix Domain Socket.
//!
//! Runtime realization of `AgoraSpec.MemoryContextVersionC` Theorems 7.1–7.6:
//! - Single-writer exclusive lock (`fs2` owned exclusively by this process)
//! - HMAC-SHA256 capability authentication + strictly monotonic `nonce` anti-replay
//! - Active Lean 4 specification digest binding (`AGORA_SPEC_CERTIFICATE.json` SHA-256)
//! - Fail-closed CRC32C checksum validation before atomic `WriteBatch` commits
//! - MVCC `Snapshot` point-in-time reads (`SNAP_OPEN` / `SNAP_GET` / `SNAP_CLOSE`)
//! - Lexicographic prefix scans (`SCAN`) across 4-plane keyspaces (`emb:*`, `stm:*`, `ep:*`,
//!   `fail:*`, `code:*`, `lean:*`, `graph:adj:*`, `receipt:*`, `amcp:*`).

use std::collections::HashMap;
use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use rusty_leveldb::{AsyncDB, Options, SnapshotRef, WriteBatch};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Mutex, Notify};

// ============================================================================
// Pure-Rust FIPS 180-4 SHA-256 & RFC 2104 HMAC-SHA256 (zero external crypto)
// ============================================================================

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
    0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
    0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
    0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
    0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
    0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
    0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
    0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
    0xc67178f2,
];

const SHA256_H0: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
    0x5be0cd19,
];

pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h = SHA256_H0;
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0x00);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut k_block = [0u8; 64];
    if key.len() > 64 {
        let digest = sha256(key);
        k_block[..32].copy_from_slice(&digest);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k_block[i];
        opad[i] ^= k_block[i];
    }

    let mut inner = Vec::with_capacity(64 + msg.len());
    inner.extend_from_slice(&ipad);
    inner.extend_from_slice(msg);
    let inner_hash = sha256(&inner);

    let mut outer = Vec::with_capacity(64 + 32);
    outer.extend_from_slice(&opad);
    outer.extend_from_slice(&inner_hash);
    sha256(&outer)
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

fn hex_decode(s: &str) -> Result<Vec<u8>, String> {
    if s.len() % 2 != 0 {
        return Err("odd hex length".to_string());
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for i in (0..bytes.len()).step_by(2) {
        let hi = hex_nibble(bytes[i])?;
        let lo = hex_nibble(bytes[i + 1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Result<u8, String> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(format!("invalid hex byte: {}", b)),
    }
}

fn crc32c_hex(bytes: &[u8]) -> String {
    format!("{:08x}", crc32c::crc32c(bytes))
}

// ============================================================================
// RunuX Capability Gate & Broker State (Theorems 7.1–7.6)
// ============================================================================

struct WriteGuardState {
    last_nonce: u64,
}

struct SnapshotRegistry {
    next_id: u64,
    handles: HashMap<u64, SnapshotRef>,
}

pub struct BrokerState {
    db: AsyncDB,
    cap_key: Vec<u8>,
    expected_spec_sha256: String,
    write_guard: Mutex<WriteGuardState>,
    snapshots: Mutex<SnapshotRegistry>,
    shutdown: Notify,
    shutdown_flag: AtomicBool,
}

impl BrokerState {
    pub fn new(db: AsyncDB, cap_key: Vec<u8>, expected_spec_sha256: String) -> Self {
        Self {
            db,
            cap_key,
            expected_spec_sha256,
            write_guard: Mutex::new(WriteGuardState { last_nonce: 0 }),
            snapshots: Mutex::new(SnapshotRegistry {
                next_id: 1,
                handles: HashMap::new(),
            }),
            shutdown: Notify::new(),
            shutdown_flag: AtomicBool::new(false),
        }
    }

    /// Signal broker shutdown without lost-wakeup races between `listener.accept()` and `select!`.
    pub fn request_shutdown(&self) {
        self.shutdown_flag.store(true, Ordering::Release);
        self.shutdown.notify_one();
        self.shutdown.notify_waiters();
    }

    fn verify_and_advance_capability(
        &self,
        guard: &mut WriteGuardState,
        op: &str,
        nonce: u64,
        spec_sha: &str,
        crc_hex: &str,
        hmac_hex: &str,
        payload_bytes: &[u8],
        canonical_payload: &str,
    ) -> Result<(), String> {
        if spec_sha != self.expected_spec_sha256 {
            return Err("SPEC_DIGEST_MISMATCH".to_string());
        }
        if nonce <= guard.last_nonce {
            return Err(format!(
                "REPLAY_NONCE_REJECTED:{}_le_{}",
                nonce, guard.last_nonce
            ));
        }
        let actual_crc = crc32c_hex(payload_bytes);
        if !ct_eq(actual_crc.as_bytes(), crc_hex.to_ascii_lowercase().as_bytes()) {
            return Err("CRC32C_MISMATCH".to_string());
        }
        let canonical = format!(
            "{}|{}|{}|{}|{}",
            op, nonce, spec_sha, actual_crc, canonical_payload
        );
        let expected_hmac = hex_encode(&hmac_sha256(&self.cap_key, canonical.as_bytes()));
        if !ct_eq(
            expected_hmac.as_bytes(),
            hmac_hex.to_ascii_lowercase().as_bytes(),
        ) {
            return Err("HMAC_CAPABILITY_INVALID".to_string());
        }
        guard.last_nonce = nonce;
        Ok(())
    }

    pub async fn handle_line(&self, line: &str) -> String {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return "ERR EMPTY_FRAME".to_string();
        }
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        match parts[0] {
            "PING" => {
                let last_nonce = self.write_guard.lock().await.last_nonce;
                format!("OK PONG {} {}", self.expected_spec_sha256, last_nonce)
            }
            "GET" => {
                if parts.len() != 2 {
                    return "ERR USAGE_GET".to_string();
                }
                let key = match hex_decode(parts[1]) {
                    Ok(k) => k,
                    Err(e) => return format!("ERR HEX {}", e),
                };
                match self.db.get(key).await {
                    Ok(Some(v)) => format!("OK VAL {}", hex_encode(&v)),
                    Ok(None) => "OK NONE".to_string(),
                    Err(e) => format!("ERR DB {}", e.err),
                }
            }
            "SCAN" => {
                if parts.len() != 3 {
                    return "ERR USAGE_SCAN".to_string();
                }
                let prefix = match hex_decode(parts[1]) {
                    Ok(p) => p,
                    Err(e) => return format!("ERR HEX {}", e),
                };
                let limit: usize = match parts[2].parse() {
                    Ok(n) if n <= 10_000 => n,
                    _ => return "ERR INVALID_LIMIT".to_string(),
                };
                match self.db.scan_prefix(prefix, limit).await {
                    Ok(entries) => {
                        let mut out = format!("OK LIST {}", entries.len());
                        for (k, v) in entries {
                            out.push(' ');
                            out.push_str(&hex_encode(&k));
                            out.push('=');
                            out.push_str(&hex_encode(&v));
                        }
                        out
                    }
                    Err(e) => format!("ERR DB {}", e.err),
                }
            }
            "SNAP_OPEN" => match self.db.get_snapshot().await {
                Ok(sref) => {
                    let mut reg = self.snapshots.lock().await;
                    let id = reg.next_id;
                    reg.next_id += 1;
                    reg.handles.insert(id, sref);
                    format!("OK SNAP {}", id)
                }
                Err(e) => format!("ERR DB {}", e.err),
            },
            "SNAP_GET" => {
                if parts.len() != 3 {
                    return "ERR USAGE_SNAP_GET".to_string();
                }
                let snap_id: u64 = match parts[1].parse() {
                    Ok(id) => id,
                    Err(_) => return "ERR INVALID_SNAP_ID".to_string(),
                };
                let key = match hex_decode(parts[2]) {
                    Ok(k) => k,
                    Err(e) => return format!("ERR HEX {}", e),
                };
                let sref = {
                    let reg = self.snapshots.lock().await;
                    reg.handles.get(&snap_id).copied()
                };
                let Some(sref) = sref else {
                    return "ERR UNKNOWN_SNAPSHOT".to_string();
                };
                match self.db.get_at(sref, key).await {
                    Ok(Some(v)) => format!("OK VAL {}", hex_encode(&v)),
                    Ok(None) => "OK NONE".to_string(),
                    Err(e) => format!("ERR DB {}", e.err),
                }
            }
            "SNAP_CLOSE" => {
                if parts.len() != 2 {
                    return "ERR USAGE_SNAP_CLOSE".to_string();
                }
                let snap_id: u64 = match parts[1].parse() {
                    Ok(id) => id,
                    Err(_) => return "ERR INVALID_SNAP_ID".to_string(),
                };
                let removed = {
                    let mut reg = self.snapshots.lock().await;
                    reg.handles.remove(&snap_id)
                };
                let Some(sref) = removed else {
                    return "ERR UNKNOWN_SNAPSHOT".to_string();
                };
                match self.db.drop_snapshot(sref).await {
                    Ok(()) => "OK".to_string(),
                    Err(e) => format!("ERR DB {}", e.err),
                }
            }
            "PUT" => {
                // PUT <nonce> <spec_sha256> <crc32c_hex> <hmac_hex> <key_hex> <val_hex>
                if parts.len() != 7 {
                    return "ERR USAGE_PUT".to_string();
                }
                let nonce: u64 = match parts[1].parse() {
                    Ok(n) => n,
                    Err(_) => return "ERR INVALID_NONCE".to_string(),
                };
                let key = match hex_decode(parts[5]) {
                    Ok(k) => k,
                    Err(e) => return format!("ERR HEX {}", e),
                };
                let val = match hex_decode(parts[6]) {
                    Ok(v) => v,
                    Err(e) => return format!("ERR HEX {}", e),
                };
                let mut payload_bytes = Vec::with_capacity(key.len() + 1 + val.len());
                payload_bytes.extend_from_slice(&key);
                payload_bytes.push(0xff);
                payload_bytes.extend_from_slice(&val);
                let canonical_payload = format!("{}|{}", parts[5], parts[6]);

                let mut guard = self.write_guard.lock().await;
                if let Err(code) = self.verify_and_advance_capability(
                    &mut guard,
                    "PUT",
                    nonce,
                    parts[2],
                    parts[3],
                    parts[4],
                    &payload_bytes,
                    &canonical_payload,
                ) {
                    return format!("ERR {}", code);
                }
                match self.db.put(key, val).await {
                    Ok(()) => format!("OK {}", nonce),
                    Err(e) => format!("ERR DB {}", e.err),
                }
            }
            "DEL" => {
                // DEL <nonce> <spec_sha256> <crc32c_hex> <hmac_hex> <key_hex>
                if parts.len() != 6 {
                    return "ERR USAGE_DEL".to_string();
                }
                let nonce: u64 = match parts[1].parse() {
                    Ok(n) => n,
                    Err(_) => return "ERR INVALID_NONCE".to_string(),
                };
                let key = match hex_decode(parts[5]) {
                    Ok(k) => k,
                    Err(e) => return format!("ERR HEX {}", e),
                };
                let mut guard = self.write_guard.lock().await;
                if let Err(code) = self.verify_and_advance_capability(
                    &mut guard,
                    "DEL",
                    nonce,
                    parts[2],
                    parts[3],
                    parts[4],
                    &key,
                    parts[5],
                ) {
                    return format!("ERR {}", code);
                }
                match self.db.delete(key).await {
                    Ok(()) => format!("OK {}", nonce),
                    Err(e) => format!("ERR DB {}", e.err),
                }
            }
            "BATCH" => {
                // BATCH <nonce> <spec_sha256> <crc32c_hex> <hmac_hex> <count> <item1> ...
                // item format: P:<key_hex>:<val_hex> or D:<key_hex>
                if parts.len() < 6 {
                    return "ERR USAGE_BATCH".to_string();
                }
                let nonce: u64 = match parts[1].parse() {
                    Ok(n) => n,
                    Err(_) => return "ERR INVALID_NONCE".to_string(),
                };
                let count: usize = match parts[5].parse() {
                    Ok(c) => c,
                    Err(_) => return "ERR INVALID_COUNT".to_string(),
                };
                if parts.len() != 6 + count {
                    return "ERR BATCH_COUNT_MISMATCH".to_string();
                }
                let mut wb = WriteBatch::new();
                let mut payload_bytes = Vec::new();
                for item in &parts[6..] {
                    let fields: Vec<&str> = item.split(':').collect();
                    match fields.as_slice() {
                        ["P", k_hex, v_hex] => {
                            let k = match hex_decode(k_hex) {
                                Ok(x) => x,
                                Err(e) => return format!("ERR HEX {}", e),
                            };
                            let v = match hex_decode(v_hex) {
                                Ok(x) => x,
                                Err(e) => return format!("ERR HEX {}", e),
                            };
                            payload_bytes.push(b'P');
                            payload_bytes.extend_from_slice(&k);
                            payload_bytes.push(0xff);
                            payload_bytes.extend_from_slice(&v);
                            wb.put(&k, &v);
                        }
                        ["D", k_hex] => {
                            let k = match hex_decode(k_hex) {
                                Ok(x) => x,
                                Err(e) => return format!("ERR HEX {}", e),
                            };
                            payload_bytes.push(b'D');
                            payload_bytes.extend_from_slice(&k);
                            payload_bytes.push(0xff);
                            wb.delete(&k);
                        }
                        _ => return "ERR INVALID_BATCH_ITEM".to_string(),
                    }
                }
                let canonical_payload = parts[6..].join(";");
                let mut guard = self.write_guard.lock().await;
                if let Err(code) = self.verify_and_advance_capability(
                    &mut guard,
                    "BATCH",
                    nonce,
                    parts[2],
                    parts[3],
                    parts[4],
                    &payload_bytes,
                    &canonical_payload,
                ) {
                    return format!("ERR {}", code);
                }
                match self.db.write(wb, true).await {
                    Ok(()) => format!("OK {}", nonce),
                    Err(e) => format!("ERR DB {}", e.err),
                }
            }
            "FLUSH" => match self.db.flush().await {
                Ok(()) => "OK".to_string(),
                Err(e) => format!("ERR DB {}", e.err),
            },
            "SHUTDOWN" => {
                // SHUTDOWN <nonce> <spec_sha256> <hmac_hex>
                if parts.len() != 4 {
                    return "ERR USAGE_SHUTDOWN".to_string();
                }
                let nonce: u64 = match parts[1].parse() {
                    Ok(n) => n,
                    Err(_) => return "ERR INVALID_NONCE".to_string(),
                };
                let crc = crc32c_hex(b"SHUTDOWN");
                let mut guard = self.write_guard.lock().await;
                if let Err(code) = self.verify_and_advance_capability(
                    &mut guard,
                    "SHUTDOWN",
                    nonce,
                    parts[2],
                    &crc,
                    parts[3],
                    b"SHUTDOWN",
                    "SHUTDOWN",
                ) {
                    return format!("ERR {}", code);
                }
                self.request_shutdown();
                "OK SHUTDOWN".to_string()
            }
            _ => "ERR UNKNOWN_COMMAND".to_string(),
        }
    }
}

async fn handle_client(stream: UnixStream, state: Arc<BrokerState>) {
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let resp = state.handle_line(&line).await;
        if writer.write_all(resp.as_bytes()).await.is_err()
            || writer.write_all(b"\n").await.is_err()
            || writer.flush().await.is_err()
        {
            break;
        }
        if resp == "OK SHUTDOWN" {
            break;
        }
    }
}

pub async fn run_unix_broker(
    socket_path: &Path,
    state: Arc<BrokerState>,
) -> std::io::Result<()> {
    if socket_path.exists() {
        let _ = fs::remove_file(socket_path);
    }
    if let Some(parent) = socket_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let listener = UnixListener::bind(socket_path)?;
    fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600))?;

    loop {
        if state.shutdown_flag.load(Ordering::Acquire) {
            break;
        }
        tokio::select! {
            _ = state.shutdown.notified() => {
                if state.shutdown_flag.load(Ordering::Acquire) {
                    break;
                }
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _addr)) => {
                        let st = Arc::clone(&state);
                        tokio::spawn(async move {
                            handle_client(stream, st).await;
                        });
                    }
                    Err(e) => {
                        eprintln!("runux-brain-kv accept error: {}", e);
                    }
                }
            }
        }
    }
    let _ = state.db.flush().await;
    let _ = state.db.close().await;
    let _ = fs::remove_file(socket_path);
    Ok(())
}

struct CliArgs {
    db_path: PathBuf,
    socket_path: PathBuf,
    spec_sha256: String,
    cap_key: Vec<u8>,
}

fn parse_args() -> Result<CliArgs, String> {
    let mut db_path: Option<PathBuf> = None;
    let mut socket_path: Option<PathBuf> = None;
    let mut spec_sha256: Option<String> = None;
    let mut cap_key_file: Option<PathBuf> = None;

    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--db" => db_path = args.next().map(PathBuf::from),
            "--socket" => socket_path = args.next().map(PathBuf::from),
            "--spec-sha256" => spec_sha256 = args.next(),
            "--cap-key-file" => cap_key_file = args.next().map(PathBuf::from),
            other => return Err(format!("unknown flag: {}", other)),
        }
    }

    let db_path = db_path.ok_or("missing --db <path>")?;
    let socket_path = socket_path.ok_or("missing --socket <unix_socket_path>")?;
    let spec_sha256 = spec_sha256.ok_or("missing --spec-sha256 <64-hex>")?;
    if spec_sha256.len() != 64 {
        return Err("--spec-sha256 must be 64 hex chars".to_string());
    }

    let key_path = cap_key_file
        .or_else(|| env::var("RUNUX_KV_CAP_KEY_FILE").ok().map(PathBuf::from))
        .ok_or("missing --cap-key-file or RUNUX_KV_CAP_KEY_FILE")?;
    let cap_key = fs::read(&key_path)
        .map_err(|e| format!("failed reading capability key file: {}", e))?;
    if cap_key.is_empty() {
        return Err("capability key file is empty".to_string());
    }

    Ok(CliArgs {
        db_path,
        socket_path,
        spec_sha256,
        cap_key,
    })
}

#[tokio::main]
async fn main() {
    let cfg = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("runux-brain-kv error: {}", e);
            std::process::exit(2);
        }
    };
    let db = AsyncDB::new(&cfg.db_path, Options::default()).unwrap_or_else(|e| {
        eprintln!("runux-brain-kv failed opening rusty-leveldb: {}", e.err);
        std::process::exit(1);
    });
    let state = Arc::new(BrokerState::new(db, cfg.cap_key, cfg.spec_sha256));
    let state_sig = Arc::clone(&state);
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        state_sig.request_shutdown();
    });
    if let Err(e) = run_unix_broker(&cfg.socket_path, state).await {
        eprintln!("runux-brain-kv runtime error: {}", e);
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_tmp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = env::temp_dir().join(format!("runux_brain_kv_{}_{}", tag, nanos));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sign_put(
        key: &[u8],
        nonce: u64,
        spec_sha: &str,
        k: &[u8],
        v: &[u8],
    ) -> String {
        let mut payload = Vec::with_capacity(k.len() + 1 + v.len());
        payload.extend_from_slice(k);
        payload.push(0xff);
        payload.extend_from_slice(v);
        let crc = crc32c_hex(&payload);
        let kh = hex_encode(k);
        let vh = hex_encode(v);
        let canonical = format!("PUT|{}|{}|{}|{}|{}", nonce, spec_sha, crc, kh, vh);
        let mac = hex_encode(&hmac_sha256(key, canonical.as_bytes()));
        format!("PUT {} {} {} {} {} {}", nonce, spec_sha, crc, mac, kh, vh)
    }

    #[test]
    fn test_sha256_and_hmac_rfc4231_vectors() {
        // NIST SHA-256("abc")
        assert_eq!(
            hex_encode(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // RFC 4231 Test Case 2: Key = "Jefe", Data = "what do ya want for nothing?"
        assert_eq!(
            hex_encode(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[tokio::test]
    async fn test_runux_broker_capability_crc_mvcc_scan_and_8_concurrent_clients() {
        let dir = unique_tmp_dir("e2e");
        let db_dir = dir.join("leveldb");
        let sock = dir.join("broker.sock");
        let cap_key = b"unit-test-runux-capability-secret".to_vec();
        let spec_sha = "590c2a62229732ce1a21493d5328499946c934ba2ed675538f4f6d3fb4493b72".to_string();

        let db = AsyncDB::new(&db_dir, Options::default()).unwrap();
        let state = Arc::new(BrokerState::new(db, cap_key.clone(), spec_sha.clone()));
        let server_state = Arc::clone(&state);
        let server_sock = sock.clone();
        let server_handle = tokio::spawn(async move {
            run_unix_broker(&server_sock, server_state).await.unwrap();
        });

        // Wait briefly for socket bind
        for _ in 0..50 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(sock.exists());
        let mode = fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        async fn rpc(sock: &Path, line: &str) -> String {
            let mut stream = UnixStream::connect(sock).await.unwrap();
            stream.write_all(line.as_bytes()).await.unwrap();
            stream.write_all(b"\n").await.unwrap();
            stream.flush().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut resp = String::new();
            reader.read_line(&mut resp).await.unwrap();
            resp.trim().to_string()
        }

        // 1. Authorized PUT (nonce=1)
        let put1 = sign_put(&cap_key, 1, &spec_sha, b"stm:s1:00000001", b"turn-one");
        assert_eq!(rpc(&sock, &put1).await, "OK 1");

        // 2. Replay attack rejected (nonce=1 <= 1) — Theorem 7.3
        assert!(rpc(&sock, &put1).await.starts_with("ERR REPLAY_NONCE_REJECTED"));

        // 3. Forged HMAC rejected — Theorem 7.3
        let bad_hmac = format!(
            "PUT 2 {} {} {} {} {}",
            spec_sha,
            crc32c_hex(&[&b"stm:s1:00000002"[..], &[0xff], &b"tamper"[..]].concat()),
            "00".repeat(32),
            hex_encode(b"stm:s1:00000002"),
            hex_encode(b"tamper")
        );
        assert_eq!(rpc(&sock, &bad_hmac).await, "ERR HMAC_CAPABILITY_INVALID");
        assert_eq!(
            rpc(&sock, &format!("GET {}", hex_encode(b"stm:s1:00000002"))).await,
            "OK NONE"
        );

        // 4. Bad CRC32C fail-closed — Theorem 7.4
        let bad_crc = format!(
            "PUT 2 {} deadbeef {} {} {}",
            spec_sha,
            "00".repeat(32),
            hex_encode(b"stm:s1:00000002"),
            hex_encode(b"badcrc")
        );
        assert_eq!(rpc(&sock, &bad_crc).await, "ERR CRC32C_MISMATCH");

        // 5. MVCC Snapshot isolation across newer overwrite — Theorems 7.5–7.6
        let snap_resp = rpc(&sock, "SNAP_OPEN").await;
        assert!(snap_resp.starts_with("OK SNAP "));
        let snap_id = snap_resp.split_whitespace().nth(2).unwrap().to_string();

        let put2 = sign_put(&cap_key, 2, &spec_sha, b"stm:s1:00000001", b"turn-one-updated");
        assert_eq!(rpc(&sock, &put2).await, "OK 2");
        assert_eq!(
            rpc(&sock, &format!("GET {}", hex_encode(b"stm:s1:00000001"))).await,
            format!("OK VAL {}", hex_encode(b"turn-one-updated"))
        );
        assert_eq!(
            rpc(&sock, &format!("SNAP_GET {} {}", snap_id, hex_encode(b"stm:s1:00000001"))).await,
            format!("OK VAL {}", hex_encode(b"turn-one"))
        );
        assert_eq!(rpc(&sock, &format!("SNAP_CLOSE {}", snap_id)).await, "OK");

        // 6. 8 concurrent clients writing to 4-plane keyspaces without fs2 lock contention — Theorem 7.2
        let mut tasks = Vec::new();
        for idx in 0..8u64 {
            let s = sock.clone();
            let k = cap_key.clone();
            let sp = spec_sha.clone();
            tasks.push(tokio::spawn(async move {
                // Distinct monotonically ordered nonces per worker with slight stagger
                let nonce = 100 + idx;
                let key_str = format!("code:rs:repo:f{}.rs", idx);
                let val_str = format!("L1:pub fn f{}()", idx);
                let cmd = sign_put(&k, nonce, &sp, key_str.as_bytes(), val_str.as_bytes());
                // Stagger so nonces arrive in order while connections stay concurrent
                tokio::time::sleep(std::time::Duration::from_millis(idx * 15)).await;
                rpc(&s, &cmd).await
            }));
        }
        for t in tasks {
            let r = t.await.unwrap();
            assert!(r.starts_with("OK "), "unexpected response: {}", r);
        }

        // 7. Prefix scan across `code:rs:`
        let scan_resp = rpc(&sock, &format!("SCAN {} 50", hex_encode(b"code:rs:"))).await;
        assert!(scan_resp.starts_with("OK LIST 8 "), "scan_resp={}", scan_resp);

        // 8. Signed shutdown
        let sd_crc = crc32c_hex(b"SHUTDOWN");
        let sd_can = format!("SHUTDOWN|999|{}|{}|SHUTDOWN", spec_sha, sd_crc);
        let sd_mac = hex_encode(&hmac_sha256(&cap_key, sd_can.as_bytes()));
        assert_eq!(
            rpc(&sock, &format!("SHUTDOWN 999 {} {}", spec_sha, sd_mac)).await,
            "OK SHUTDOWN"
        );
        server_handle.await.unwrap();
        let _ = fs::remove_dir_all(&dir);
    }
}
