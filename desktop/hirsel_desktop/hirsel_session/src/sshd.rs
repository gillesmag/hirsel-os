// Native Hirsel-OS SSH-2.0 Server (`sshd`).
//
// Lets any standard Unix SSH client (macOS / Linux OpenSSH) log straight into
// Hirsel-OS (`ssh -p 2222 hirsel@127.0.0.1`) for:
//   - Full interactive ANSI `hirsel-sh` & `hirsel-repl` sessions (PTY, line editor,
//     history, Tab completion of builtins & compiled Hirsel Units, Ctrl-C/D/L/A/E/U/W)
//   - Non-interactive one-shot `exec` commands (`ssh -p 2222 hirsel@127.0.0.1 "calc 21"`,
//     `ssh -p 2222 hirsel@127.0.0.1 "ps | sort rss_mb desc | first 5"`)
//
// Cryptography (powered by `ring` 0.17):
//   - KEX       : curve25519-sha256, curve25519-sha256@libssh.org (RFC 8731)
//   - Host key  : ssh-ed25519 (persisted on Fxfs at /data/ssh/ssh_host_ed25519_key.pkcs8)
//   - Cipher    : aes256-gcm@openssh.com, aes128-gcm@openssh.com (RFC 5647 / OpenSSH AEAD)
//   - User auth : publickey (ssh-ed25519 via /data/ssh/authorized_keys) and password
//                 (salted SHA-256 hash in /data/ssh/config.json, default hirsel/hirsel)

use anyhow::{Result, anyhow, bail};
use base64::Engine as _;
use futures::channel::{mpsc, oneshot};
use futures::io::{AsyncReadExt, AsyncWriteExt};
use futures::StreamExt;
use log::{info, warn};
use ring::aead::{AES_128_GCM, AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::agreement::{EphemeralPrivateKey, UnparsedPublicKey, X25519, agree_ephemeral};
use ring::digest::{Context, SHA256, digest};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use fuchsia_async as fasync;

use crate::ShellMsg;

const SSH_DIR: &str = "/data/ssh";
const HOST_KEY_PATH: &str = "/data/ssh/ssh_host_ed25519_key.pkcs8";
const AUTH_KEYS_PATH: &str = "/data/ssh/authorized_keys";
const CONFIG_PATH: &str = "/data/ssh/config.json";
const SERVER_BANNER: &[u8] = b"SSH-2.0-HirselOS_0.1";

// SSH-2.0 Message Numbers (RFC 4250–4254)
const SSH_MSG_DISCONNECT: u8 = 1;
const SSH_MSG_IGNORE: u8 = 2;
const SSH_MSG_UNIMPLEMENTED: u8 = 3;
const SSH_MSG_DEBUG: u8 = 4;
const SSH_MSG_SERVICE_REQUEST: u8 = 5;
const SSH_MSG_SERVICE_ACCEPT: u8 = 6;
const SSH_MSG_KEXINIT: u8 = 20;
const SSH_MSG_NEWKEYS: u8 = 21;
const SSH_MSG_KEX_ECDH_INIT: u8 = 30;
const SSH_MSG_KEX_ECDH_REPLY: u8 = 31;
const SSH_MSG_USERAUTH_REQUEST: u8 = 50;
const SSH_MSG_USERAUTH_FAILURE: u8 = 51;
const SSH_MSG_USERAUTH_SUCCESS: u8 = 52;
const SSH_MSG_USERAUTH_PK_OK: u8 = 60;
const SSH_MSG_GLOBAL_REQUEST: u8 = 80;
const SSH_MSG_REQUEST_FAILURE: u8 = 82;
const SSH_MSG_CHANNEL_OPEN: u8 = 90;
const SSH_MSG_CHANNEL_OPEN_CONFIRMATION: u8 = 91;
const SSH_MSG_CHANNEL_OPEN_FAILURE: u8 = 92;
const SSH_MSG_CHANNEL_WINDOW_ADJUST: u8 = 93;
const SSH_MSG_CHANNEL_DATA: u8 = 94;
const SSH_MSG_CHANNEL_EOF: u8 = 96;
const SSH_MSG_CHANNEL_CLOSE: u8 = 97;
const SSH_MSG_CHANNEL_REQUEST: u8 = 98;
const SSH_MSG_CHANNEL_SUCCESS: u8 = 99;
const SSH_MSG_CHANNEL_FAILURE: u8 = 100;

const LOCAL_WINDOW_INITIAL: u32 = 1024 * 1024;
const LOCAL_MAX_PACKET: u32 = 32768;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SshConfig {
    pub port: u16,
    pub password_auth: bool,
    pub password_salt_hex: String,
    pub password_hash_hex: String,
}

#[derive(Clone, Debug)]
pub struct AuthorizedKey {
    pub key_type: String,
    pub pub_blob: Vec<u8>,
    pub raw_ed25519: [u8; 32],
    pub fingerprint: String,
    pub comment: String,
    pub raw_line: String,
}

pub struct SshServerState {
    pub port: u16,
    host_key_pkcs8: Vec<u8>,
    host_key_blob: Vec<u8>,
    pub host_fingerprint: String,
    pub config: SshConfig,
    pub authorized_keys: Vec<AuthorizedKey>,
    pub active_sessions: usize,
    pub total_connections: u64,
    pub auth_failures: u64,
    pub last_login: Option<String>,
}

impl SshServerState {
    pub fn load_or_init(default_port: u16) -> Self {
        let _ = std::fs::create_dir_all(SSH_DIR);
        let rng = SystemRandom::new();

        // Load or generate persistent Ed25519 host key
        let host_key_pkcs8 = match std::fs::read(HOST_KEY_PATH) {
            Ok(bytes) if Ed25519KeyPair::from_pkcs8(&bytes).is_ok() => bytes,
            _ => {
                let doc = Ed25519KeyPair::generate_pkcs8(&rng)
                    .expect("Ed25519 host key generation failed");
                let bytes = doc.as_ref().to_vec();
                let _ = write_synced(HOST_KEY_PATH, &bytes);
                bytes
            }
        };
        let kp = Ed25519KeyPair::from_pkcs8(&host_key_pkcs8)
            .expect("valid Ed25519 host key");
        let host_key_blob = encode_ed25519_pub_blob(kp.public_key().as_ref());
        let host_fingerprint = ssh_fingerprint(&host_key_blob);

        // Load or initialize config (default user `hirsel`, password `hirsel`)
        let config = match std::fs::read_to_string(CONFIG_PATH)
            .ok()
            .and_then(|s| serde_json::from_str::<SshConfig>(&s).ok())
        {
            Some(c) => c,
            None => {
                let mut salt = [0u8; 16];
                let _ = rng.fill(&mut salt);
                let salt_hex = hex_encode(&salt);
                let hash_hex = hash_password(&salt_hex, "hirsel");
                let cfg = SshConfig {
                    port: default_port,
                    password_auth: true,
                    password_salt_hex: salt_hex,
                    password_hash_hex: hash_hex,
                };
                let _ = save_config(&cfg);
                cfg
            }
        };

        let authorized_keys = load_authorized_keys();

        Self {
            port: config.port,
            host_key_pkcs8,
            host_key_blob,
            host_fingerprint,
            config,
            authorized_keys,
            active_sessions: 0,
            total_connections: 0,
            auth_failures: 0,
            last_login: None,
        }
    }

    pub fn host_keypair(&self) -> Result<Ed25519KeyPair> {
        Ed25519KeyPair::from_pkcs8(&self.host_key_pkcs8)
            .map_err(|_| anyhow!("failed to load Ed25519 host key"))
    }

    pub fn host_key_blob(&self) -> &[u8] {
        &self.host_key_blob
    }

    pub fn verify_password(&self, user: &str, password: &str) -> bool {
        if !self.config.password_auth {
            return false;
        }
        if !matches!(user, "hirsel" | "root" | "admin") {
            return false;
        }
        let candidate = hash_password(&self.config.password_salt_hex, password);
        ct_eq(
            candidate.as_bytes(),
            self.config.password_hash_hex.as_bytes(),
        )
    }

    pub fn set_password(&mut self, new_password: &str) -> Result<()> {
        if new_password.is_empty() {
            bail!("password cannot be empty");
        }
        let rng = SystemRandom::new();
        let mut salt = [0u8; 16];
        rng.fill(&mut salt)
            .map_err(|_| anyhow!("CSPRNG failed"))?;
        let salt_hex = hex_encode(&salt);
        self.config.password_salt_hex = salt_hex.clone();
        self.config.password_hash_hex = hash_password(&salt_hex, new_password);
        save_config(&self.config)
    }

    pub fn set_password_auth(&mut self, enabled: bool) -> Result<()> {
        self.config.password_auth = enabled;
        save_config(&self.config)
    }

    pub fn add_authorized_key(&mut self, line: &str) -> Result<AuthorizedKey> {
        let parsed = parse_authorized_key_line(line)?;
        if self
            .authorized_keys
            .iter()
            .any(|k| k.pub_blob == parsed.pub_blob)
        {
            return Ok(parsed);
        }
        self.authorized_keys.push(parsed.clone());
        self.save_authorized_keys()?;
        Ok(parsed)
    }

    pub fn remove_authorized_key(&mut self, one_based_idx: usize) -> Result<String> {
        if one_based_idx == 0 || one_based_idx > self.authorized_keys.len() {
            bail!("key index {one_based_idx} out of range (1..={})", self.authorized_keys.len());
        }
        let removed = self.authorized_keys.remove(one_based_idx - 1);
        self.save_authorized_keys()?;
        Ok(removed.fingerprint)
    }

    fn save_authorized_keys(&self) -> Result<()> {
        let _ = std::fs::create_dir_all(SSH_DIR);
        let mut content = String::new();
        for k in &self.authorized_keys {
            content.push_str(&k.raw_line);
            content.push('\n');
        }
        write_synced(AUTH_KEYS_PATH, content.as_bytes())
    }

    pub fn find_authorized_key(&self, pub_blob: &[u8]) -> Option<AuthorizedKey> {
        self.authorized_keys
            .iter()
            .find(|k| k.pub_blob == pub_blob)
            .cloned()
    }

    pub fn status_json(&self) -> Value {
        json!({
            "listening": true,
            "port": self.port,
            "connect": format!("ssh -p {} hirsel@127.0.0.1", self.port),
            "host_fingerprint": self.host_fingerprint,
            "password_auth": self.config.password_auth,
            "authorized_keys": self.authorized_keys.len(),
            "active_sessions": self.active_sessions,
            "total_connections": self.total_connections,
            "auth_failures": self.auth_failures,
            "last_login": self.last_login,
        })
    }

    pub fn keys_json(&self) -> Value {
        let rows: Vec<Value> = self
            .authorized_keys
            .iter()
            .enumerate()
            .map(|(i, k)| {
                json!({
                    "idx": i + 1,
                    "type": k.key_type,
                    "fingerprint": k.fingerprint,
                    "comment": k.comment,
                })
            })
            .collect();
        Value::Array(rows)
    }
}

fn write_synced(path: &str, bytes: &[u8]) -> Result<()> {
    use std::io::Write as _;
    let mut f = std::fs::File::create(path)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    Ok(())
}

fn save_config(cfg: &SshConfig) -> Result<()> {
    let _ = std::fs::create_dir_all(SSH_DIR);
    let data = serde_json::to_string_pretty(cfg)?;
    write_synced(CONFIG_PATH, data.as_bytes())
}

fn load_authorized_keys() -> Vec<AuthorizedKey> {
    let Ok(raw) = std::fs::read_to_string(AUTH_KEYS_PATH) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in raw.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if let Ok(k) = parse_authorized_key_line(t) {
            out.push(k);
        }
    }
    out
}

pub fn parse_authorized_key_line(line: &str) -> Result<AuthorizedKey> {
    let trimmed = line.trim();
    let mut parts = trimmed.split_whitespace();
    let key_type = parts
        .next()
        .ok_or_else(|| anyhow!("empty public key"))?
        .to_string();
    if key_type != "ssh-ed25519" {
        bail!("unsupported key type `{key_type}` (only `ssh-ed25519` is supported)");
    }
    let b64 = parts
        .next()
        .ok_or_else(|| anyhow!("missing base64 key data"))?;
    let comment = parts.collect::<Vec<_>>().join(" ");
    let pub_blob = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .map_err(|e| anyhow!("invalid base64 key data: {e}"))?;
    let raw_ed25519 = extract_ed25519_raw(&pub_blob)?;
    let fingerprint = ssh_fingerprint(&pub_blob);
    let raw_line = if comment.is_empty() {
        format!("{key_type} {b64}")
    } else {
        format!("{key_type} {b64} {comment}")
    };
    Ok(AuthorizedKey {
        key_type,
        pub_blob,
        raw_ed25519,
        fingerprint,
        comment,
        raw_line,
    })
}

fn extract_ed25519_raw(pub_blob: &[u8]) -> Result<[u8; 32]> {
    let mut r = SshReader::new(pub_blob);
    let kt = r.read_string()?;
    if kt != "ssh-ed25519" {
        bail!("key blob type mismatch: {kt}");
    }
    let raw = r.read_bytes()?;
    if raw.len() != 32 {
        bail!("invalid ed25519 public key length: {}", raw.len());
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(raw);
    Ok(out)
}

fn encode_ed25519_pub_blob(pubkey32: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    put_str(&mut out, b"ssh-ed25519");
    put_str(&mut out, pubkey32);
    out
}

fn ssh_fingerprint(pub_blob: &[u8]) -> String {
    let d = digest(&SHA256, pub_blob);
    let b64 = base64::engine::general_purpose::STANDARD_NO_PAD.encode(d.as_ref());
    format!("SHA256:{b64}")
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn hash_password(salt_hex: &str, password: &str) -> String {
    let mut ctx = Context::new(&SHA256);
    ctx.update(salt_hex.as_bytes());
    ctx.update(b":");
    ctx.update(password.as_bytes());
    hex_encode(ctx.finish().as_ref())
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

// ── SSH Binary Wire Encoding / Decoding ──────────────────────────────────────

fn put_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_be_bytes());
}

fn put_str(buf: &mut Vec<u8>, data: &[u8]) {
    put_u32(buf, data.len() as u32);
    buf.extend_from_slice(data);
}

fn put_mpint(buf: &mut Vec<u8>, raw: &[u8]) -> Result<()> {
    let mut start = 0;
    while start < raw.len() && raw[start] == 0 {
        start += 1;
    }
    let trimmed = &raw[start..];
    if trimmed.is_empty() {
        bail!("all-zero shared secret");
    }
    if (trimmed[0] & 0x80) != 0 {
        put_u32(buf, (trimmed.len() + 1) as u32);
        buf.push(0);
        buf.extend_from_slice(trimmed);
    } else {
        put_u32(buf, trimmed.len() as u32);
        buf.extend_from_slice(trimmed);
    }
    Ok(())
}

struct SshReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> SshReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn read_u8(&mut self) -> Result<u8> {
        if self.pos >= self.buf.len() {
            bail!("unexpected EOF reading u8");
        }
        let v = self.buf[self.pos];
        self.pos += 1;
        Ok(v)
    }

    fn read_bool(&mut self) -> Result<bool> {
        Ok(self.read_u8()? != 0)
    }

    fn read_u32(&mut self) -> Result<u32> {
        if self.pos + 4 > self.buf.len() {
            bail!("unexpected EOF reading u32");
        }
        let v = u32::from_be_bytes([
            self.buf[self.pos],
            self.buf[self.pos + 1],
            self.buf[self.pos + 2],
            self.buf[self.pos + 3],
        ]);
        self.pos += 4;
        Ok(v)
    }

    fn read_bytes(&mut self) -> Result<&'a [u8]> {
        let len = self.read_u32()? as usize;
        if self.pos + len > self.buf.len() {
            bail!("unexpected EOF reading {len} bytes");
        }
        let s = &self.buf[self.pos..self.pos + len];
        self.pos += len;
        Ok(s)
    }

    fn read_string(&mut self) -> Result<String> {
        let b = self.read_bytes()?;
        Ok(String::from_utf8_lossy(b).into_owned())
    }

    fn skip(&mut self, n: usize) -> Result<()> {
        if self.pos + n > self.buf.len() {
            bail!("unexpected EOF skipping {n} bytes");
        }
        self.pos += n;
        Ok(())
    }
}

// ── AES-GCM Cipher (OpenSSH aes256-gcm@openssh.com / aes128-gcm@openssh.com) ──

#[derive(Clone, Copy, Debug)]
enum GcmKind {
    Aes256,
    Aes128,
}

impl GcmKind {
    fn key_len(self) -> usize {
        match self {
            GcmKind::Aes256 => 32,
            GcmKind::Aes128 => 16,
        }
    }
}

struct GcmState {
    key: LessSafeKey,
    iv: [u8; 12],
}

impl GcmState {
    fn new(kind: GcmKind, key_bytes: &[u8], iv_bytes: &[u8]) -> Result<Self> {
        let alg = match kind {
            GcmKind::Aes256 => &AES_256_GCM,
            GcmKind::Aes128 => &AES_128_GCM,
        };
        let uk = UnboundKey::new(alg, key_bytes)
            .map_err(|_| anyhow!("invalid AES-GCM key length"))?;
        let mut iv = [0u8; 12];
        iv.copy_from_slice(&iv_bytes[..12]);
        Ok(Self {
            key: LessSafeKey::new(uk),
            iv,
        })
    }

    fn next_nonce(&mut self) -> Nonce {
        let nonce = Nonce::assume_unique_for_key(self.iv);
        let ctr = u64::from_be_bytes([
            self.iv[4], self.iv[5], self.iv[6], self.iv[7],
            self.iv[8], self.iv[9], self.iv[10], self.iv[11],
        ]);
        let next = ctr.wrapping_add(1).to_be_bytes();
        self.iv[4..12].copy_from_slice(&next);
        nonce
    }
}

// ── SSH Transport Connection ─────────────────────────────────────────────────

struct SshConn {
    stream: fasync::net::TcpStream,
    rng: SystemRandom,
    v_c: Vec<u8>,
    session_id: Option<Vec<u8>>,
    dec: Option<GcmState>,
    enc: Option<GcmState>,
}

impl SshConn {
    fn new(stream: fasync::net::TcpStream) -> Self {
        Self {
            stream,
            rng: SystemRandom::new(),
            v_c: Vec::new(),
            session_id: None,
            dec: None,
            enc: None,
        }
    }

    async fn exchange_banners(&mut self) -> Result<()> {
        let mut banner = Vec::with_capacity(SERVER_BANNER.len() + 2);
        banner.extend_from_slice(SERVER_BANNER);
        banner.extend_from_slice(b"\r\n");
        self.stream.write_all(&banner).await?;
        self.stream.flush().await?;

        // Read lines until we get one starting with "SSH-" (RFC 4253 §4.2)
        for _ in 0..32 {
            let mut line = Vec::with_capacity(64);
            let mut byte = [0u8; 1];
            loop {
                let n = self.stream.read(&mut byte).await?;
                if n == 0 {
                    bail!("EOF while reading SSH banner");
                }
                if byte[0] == b'\n' {
                    break;
                }
                if line.len() < 255 {
                    line.push(byte[0]);
                }
            }
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            if line.starts_with(b"SSH-2.") {
                self.v_c = line;
                return Ok(());
            }
        }
        bail!("client did not send SSH-2.0 banner");
    }

    async fn send_packet(&mut self, payload: &[u8]) -> Result<()> {
        if let Some(enc) = self.enc.as_mut() {
            // OpenSSH aes*-gcm@openssh.com:
            //   4-byte packet_length (cleartext AAD)
            //   encrypted(1-byte pad_len || payload || random padding) [multiple of 16, pad_len >= 4]
            //   16-byte GCM tag
            let unpadded = 1 + payload.len();
            let mut pad_len = (16 - (unpadded % 16)) % 16;
            if pad_len < 4 {
                pad_len += 16;
            }
            let pkt_len = (unpadded + pad_len) as u32;
            let len_bytes = pkt_len.to_be_bytes();

            let mut in_out = Vec::with_capacity(pkt_len as usize + 16);
            in_out.push(pad_len as u8);
            in_out.extend_from_slice(payload);
            let pad_start = in_out.len();
            in_out.resize(pad_start + pad_len, 0);
            self.rng
                .fill(&mut in_out[pad_start..])
                .map_err(|_| anyhow!("CSPRNG failed"))?;

            let nonce = enc.next_nonce();
            enc.key
                .seal_in_place_append_tag(nonce, Aad::from(&len_bytes), &mut in_out)
                .map_err(|_| anyhow!("AES-GCM seal failed"))?;

            let mut wire = Vec::with_capacity(4 + in_out.len());
            wire.extend_from_slice(&len_bytes);
            wire.extend_from_slice(&in_out);
            self.stream.write_all(&wire).await?;
            self.stream.flush().await?;
        } else {
            // Unencrypted binary packet (RFC 4253 §6)
            let unpadded = 5 + payload.len();
            let mut pad_len = (8 - (unpadded % 8)) % 8;
            if pad_len < 4 {
                pad_len += 8;
            }
            let pkt_len = (1 + payload.len() + pad_len) as u32;
            let mut wire = Vec::with_capacity(4 + pkt_len as usize);
            wire.extend_from_slice(&pkt_len.to_be_bytes());
            wire.push(pad_len as u8);
            wire.extend_from_slice(payload);
            let pad_start = wire.len();
            wire.resize(pad_start + pad_len, 0);
            self.rng
                .fill(&mut wire[pad_start..])
                .map_err(|_| anyhow!("CSPRNG failed"))?;
            self.stream.write_all(&wire).await?;
            self.stream.flush().await?;
        }
        Ok(())
    }

    async fn recv_packet(&mut self) -> Result<Vec<u8>> {
        loop {
            let mut len_bytes = [0u8; 4];
            self.stream.read_exact(&mut len_bytes).await?;
            let pkt_len = u32::from_be_bytes(len_bytes) as usize;
            if pkt_len < 2 || pkt_len > 262_144 {
                bail!("invalid SSH packet length: {pkt_len}");
            }

            let payload = if let Some(dec) = self.dec.as_mut() {
                if pkt_len % 16 != 0 {
                    bail!("GCM packet length {pkt_len} not multiple of 16");
                }
                let mut buf = vec![0u8; pkt_len + 16];
                self.stream.read_exact(&mut buf).await?;
                let nonce = dec.next_nonce();
                let plain = dec
                    .key
                    .open_in_place(nonce, Aad::from(&len_bytes), &mut buf)
                    .map_err(|_| anyhow!("AES-GCM authentication failed"))?;
                let pad_len = plain[0] as usize;
                if pad_len < 4 || 1 + pad_len > plain.len() {
                    bail!("invalid SSH padding length: {pad_len}");
                }
                plain[1..plain.len() - pad_len].to_vec()
            } else {
                let mut buf = vec![0u8; pkt_len];
                self.stream.read_exact(&mut buf).await?;
                let pad_len = buf[0] as usize;
                if pad_len < 4 || 1 + pad_len > buf.len() {
                    bail!("invalid SSH padding length: {pad_len}");
                }
                buf[1..buf.len() - pad_len].to_vec()
            };

            if payload.is_empty() {
                continue;
            }
            match payload[0] {
                SSH_MSG_IGNORE | SSH_MSG_DEBUG => continue,
                SSH_MSG_DISCONNECT => bail!("client disconnected"),
                _ => return Ok(payload),
            }
        }
    }

    fn build_kexinit(&self) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(256);
        out.push(SSH_MSG_KEXINIT);
        let mut cookie = [0u8; 16];
        self.rng
            .fill(&mut cookie)
            .map_err(|_| anyhow!("CSPRNG failed"))?;
        out.extend_from_slice(&cookie);
        put_str(&mut out, b"curve25519-sha256,curve25519-sha256@libssh.org");
        put_str(&mut out, b"ssh-ed25519");
        put_str(&mut out, b"aes256-gcm@openssh.com,aes128-gcm@openssh.com");
        put_str(&mut out, b"aes256-gcm@openssh.com,aes128-gcm@openssh.com");
        put_str(&mut out, b"hmac-sha2-256");
        put_str(&mut out, b"hmac-sha2-256");
        put_str(&mut out, b"none");
        put_str(&mut out, b"none");
        put_str(&mut out, b"");
        put_str(&mut out, b"");
        out.push(0); // first_kex_packet_follows = false
        put_u32(&mut out, 0); // reserved
        Ok(out)
    }

    async fn perform_kex(
        &mut self,
        state: &Arc<Mutex<SshServerState>>,
        initial_client_kexinit: Option<Vec<u8>>,
    ) -> Result<()> {
        let i_s = self.build_kexinit()?;
        self.send_packet(&i_s).await?;

        let i_c = match initial_client_kexinit {
            Some(p) => p,
            None => {
                let p = self.recv_packet().await?;
                if p.first().copied() != Some(SSH_MSG_KEXINIT) {
                    bail!("expected SSH_MSG_KEXINIT, got {:?}", p.first());
                }
                p
            }
        };

        // Parse client's KEXINIT algorithm lists
        let mut r = SshReader::new(&i_c);
        let _msg = r.read_u8()?;
        r.skip(16)?; // cookie
        let kex_c = r.read_string()?;
        let hostkey_c = r.read_string()?;
        let enc_c2s_c = r.read_string()?;
        let enc_s2c_c = r.read_string()?;
        let _mac_c2s_c = r.read_string()?;
        let _mac_s2c_c = r.read_string()?;
        let _comp_c2s_c = r.read_string()?;
        let _comp_s2c_c = r.read_string()?;
        let _lang_c2s = r.read_string()?;
        let _lang_s2c = r.read_string()?;
        let first_follows = r.read_bool()?;

        let chosen_kex = negotiate(
            &kex_c,
            &["curve25519-sha256", "curve25519-sha256@libssh.org"],
        )
        .ok_or_else(|| anyhow!("no common KEX algorithm (client offered: {kex_c})"))?;
        let chosen_hk = negotiate(&hostkey_c, &["ssh-ed25519"])
            .ok_or_else(|| anyhow!("no common hostkey algorithm (client offered: {hostkey_c})"))?;
        let chosen_c2s = negotiate(&enc_c2s_c, &["aes256-gcm@openssh.com", "aes128-gcm@openssh.com"])
            .ok_or_else(|| anyhow!("no common c2s cipher (client offered: {enc_c2s_c})"))?;
        let chosen_s2c = negotiate(&enc_s2c_c, &["aes256-gcm@openssh.com", "aes128-gcm@openssh.com"])
            .ok_or_else(|| anyhow!("no common s2c cipher (client offered: {enc_s2c_c})"))?;

        // If client guessed wrong on first_kex_packet_follows, discard the guessed packet.
        if first_follows {
            let first_kex = kex_c.split(',').next().unwrap_or("");
            let first_hk = hostkey_c.split(',').next().unwrap_or("");
            if first_kex != chosen_kex || first_hk != chosen_hk {
                let _ = self.recv_packet().await?;
            }
        }

        // Receive SSH_MSG_KEX_ECDH_INIT (30)
        let ecdh_init = self.recv_packet().await?;
        if ecdh_init.first().copied() != Some(SSH_MSG_KEX_ECDH_INIT) {
            bail!("expected SSH_MSG_KEX_ECDH_INIT, got {:?}", ecdh_init.first());
        }
        let mut r = SshReader::new(&ecdh_init[1..]);
        let q_c = r.read_bytes()?.to_vec();
        if q_c.len() != 32 {
            bail!("invalid X25519 client public key length: {}", q_c.len());
        }

        // Generate ephemeral X25519 keypair and compute shared secret K
        let my_priv = EphemeralPrivateKey::generate(&X25519, &self.rng)
            .map_err(|_| anyhow!("X25519 keygen failed"))?;
        let q_s = my_priv
            .compute_public_key()
            .map_err(|_| anyhow!("X25519 pubkey failed"))?
            .as_ref()
            .to_vec();
        let peer_pub = UnparsedPublicKey::new(&X25519, &q_c);
        let k_bytes: Vec<u8> = agree_ephemeral(my_priv, &peer_pub, |shared| shared.to_vec())
            .map_err(|_| anyhow!("X25519 agreement failed"))?;

        let (k_s, host_kp) = {
            let st = state.lock().map_err(|_| anyhow!("ssh state poisoned"))?;
            (st.host_key_blob().to_vec(), st.host_keypair()?)
        };

        // Compute exchange hash H = SHA256(V_C || V_S || I_C || I_S || K_S || Q_C || Q_S || mpint(K))
        let mut k_mpint = Vec::with_capacity(40);
        put_mpint(&mut k_mpint, &k_bytes)?;

        let mut h_input = Vec::with_capacity(1024);
        put_str(&mut h_input, &self.v_c);
        put_str(&mut h_input, SERVER_BANNER);
        put_str(&mut h_input, &i_c);
        put_str(&mut h_input, &i_s);
        put_str(&mut h_input, &k_s);
        put_str(&mut h_input, &q_c);
        put_str(&mut h_input, &q_s);
        h_input.extend_from_slice(&k_mpint);
        let h_digest = digest(&SHA256, &h_input);
        let h = h_digest.as_ref();

        if self.session_id.is_none() {
            self.session_id = Some(h.to_vec());
        }
        let session_id = self.session_id.as_ref().unwrap().clone();

        // Sign H with persistent Ed25519 host key
        let sig = host_kp.sign(h);
        let mut sig_blob = Vec::with_capacity(96);
        put_str(&mut sig_blob, b"ssh-ed25519");
        put_str(&mut sig_blob, sig.as_ref());

        // Send SSH_MSG_KEX_ECDH_REPLY (31)
        let mut reply = Vec::with_capacity(256);
        reply.push(SSH_MSG_KEX_ECDH_REPLY);
        put_str(&mut reply, &k_s);
        put_str(&mut reply, &q_s);
        put_str(&mut reply, &sig_blob);
        self.send_packet(&reply).await?;

        // Send SSH_MSG_NEWKEYS (21) and activate outbound cipher
        self.send_packet(&[SSH_MSG_NEWKEYS]).await?;

        let c2s_kind = if chosen_c2s == "aes256-gcm@openssh.com" {
            GcmKind::Aes256
        } else {
            GcmKind::Aes128
        };
        let s2c_kind = if chosen_s2c == "aes256-gcm@openssh.com" {
            GcmKind::Aes256
        } else {
            GcmKind::Aes128
        };

        let iv_c2s = derive_key(&k_mpint, h, b'A', &session_id, 12);
        let iv_s2c = derive_key(&k_mpint, h, b'B', &session_id, 12);
        let key_c2s = derive_key(&k_mpint, h, b'C', &session_id, c2s_kind.key_len());
        let key_s2c = derive_key(&k_mpint, h, b'D', &session_id, s2c_kind.key_len());

        self.enc = Some(GcmState::new(s2c_kind, &key_s2c, &iv_s2c)?);

        // Wait for client's SSH_MSG_NEWKEYS (21) and activate inbound cipher
        let nk = self.recv_packet().await?;
        if nk.first().copied() != Some(SSH_MSG_NEWKEYS) {
            bail!("expected SSH_MSG_NEWKEYS, got {:?}", nk.first());
        }
        self.dec = Some(GcmState::new(c2s_kind, &key_c2s, &iv_c2s)?);
        Ok(())
    }

    async fn authenticate(
        &mut self,
        state: &Arc<Mutex<SshServerState>>,
        peer: SocketAddr,
        tx: &mut mpsc::UnboundedSender<ShellMsg>,
    ) -> Result<String> {
        // Expect SSH_MSG_SERVICE_REQUEST ("ssh-userauth")
        let req = self.recv_packet().await?;
        if req.first().copied() != Some(SSH_MSG_SERVICE_REQUEST) {
            bail!("expected SSH_MSG_SERVICE_REQUEST");
        }
        let mut r = SshReader::new(&req[1..]);
        let svc = r.read_string()?;
        if svc != "ssh-userauth" {
            bail!("unsupported service request: {svc}");
        }
        let mut accept = Vec::new();
        accept.push(SSH_MSG_SERVICE_ACCEPT);
        put_str(&mut accept, b"ssh-userauth");
        self.send_packet(&accept).await?;

        let session_id = self
            .session_id
            .clone()
            .ok_or_else(|| anyhow!("missing session_id"))?;

        let mut failures = 0u32;
        loop {
            let pkt = self.recv_packet().await?;
            if pkt[0] == SSH_MSG_KEXINIT {
                self.perform_kex(state, Some(pkt)).await?;
                continue;
            }
            if pkt[0] != SSH_MSG_USERAUTH_REQUEST {
                continue;
            }
            let mut r = SshReader::new(&pkt[1..]);
            let user = r.read_string()?;
            let service = r.read_string()?;
            let method = r.read_string()?;

            if service != "ssh-connection" {
                self.send_auth_failure(state).await?;
                continue;
            }

            match method.as_str() {
                "publickey" => {
                    let has_sig = r.read_bool()?;
                    let alg = r.read_string()?;
                    let pub_blob = r.read_bytes()?.to_vec();

                    let matched = if alg == "ssh-ed25519" {
                        state
                            .lock()
                            .ok()
                            .and_then(|st| st.find_authorized_key(&pub_blob))
                    } else {
                        None
                    };

                    if let Some(auth_key) = matched {
                        if !has_sig {
                            let mut ok_pkt = Vec::with_capacity(64 + pub_blob.len());
                            ok_pkt.push(SSH_MSG_USERAUTH_PK_OK);
                            put_str(&mut ok_pkt, alg.as_bytes());
                            put_str(&mut ok_pkt, &pub_blob);
                            self.send_packet(&ok_pkt).await?;
                            continue;
                        }
                        let sig_outer = r.read_bytes()?;
                        let mut sr = SshReader::new(sig_outer);
                        let sig_alg = sr.read_string()?;
                        let sig_bytes = sr.read_bytes()?;
                        if sig_alg == "ssh-ed25519" && sig_bytes.len() == 64 {
                            let mut signed = Vec::with_capacity(256 + pub_blob.len());
                            put_str(&mut signed, &session_id);
                            signed.push(SSH_MSG_USERAUTH_REQUEST);
                            put_str(&mut signed, user.as_bytes());
                            put_str(&mut signed, service.as_bytes());
                            put_str(&mut signed, b"publickey");
                            signed.push(1);
                            put_str(&mut signed, alg.as_bytes());
                            put_str(&mut signed, &pub_blob);

                            let verifier =
                                ring::signature::UnparsedPublicKey::new(&ED25519, &auth_key.raw_ed25519);
                            if verifier.verify(&signed, sig_bytes).is_ok() {
                                self.send_packet(&[SSH_MSG_USERAUTH_SUCCESS]).await?;
                                if let Ok(mut st) = state.lock() {
                                    st.last_login = Some(format!(
                                        "{user}@{peer} (publickey {})",
                                        auth_key.fingerprint
                                    ));
                                }
                                let _ = tx.unbounded_send(ShellMsg::AuditEvent {
                                    entry: format!(
                                        "ssh LOGIN {user} from {peer} via publickey {}",
                                        auth_key.fingerprint
                                    ),
                                });
                                return Ok(user);
                            }
                        }
                    }
                    failures += 1;
                    self.send_auth_failure(state).await?;
                }
                "password" => {
                    let _change_req = r.read_bool()?;
                    let password = r.read_string()?;
                    let ok = state
                        .lock()
                        .map(|st| st.verify_password(&user, &password))
                        .unwrap_or(false);
                    if ok {
                        self.send_packet(&[SSH_MSG_USERAUTH_SUCCESS]).await?;
                        if let Ok(mut st) = state.lock() {
                            st.last_login = Some(format!("{user}@{peer} (password)"));
                        }
                        let _ = tx.unbounded_send(ShellMsg::AuditEvent {
                            entry: format!("ssh LOGIN {user} from {peer} via password"),
                        });
                        return Ok(user);
                    }
                    failures += 1;
                    if let Ok(mut st) = state.lock() {
                        st.auth_failures += 1;
                    }
                    let _ = tx.unbounded_send(ShellMsg::AuditEvent {
                        entry: format!("ssh AUTH FAIL {user} from {peer} (password)"),
                    });
                    self.send_auth_failure(state).await?;
                }
                "none" => {
                    self.send_auth_failure(state).await?;
                }
                _ => {
                    failures += 1;
                    self.send_auth_failure(state).await?;
                }
            }

            if failures >= 6 {
                let mut disc = Vec::new();
                disc.push(SSH_MSG_DISCONNECT);
                put_u32(&mut disc, 14); // SSH_DISCONNECT_NO_MORE_AUTH_METHODS_AVAILABLE
                put_str(&mut disc, b"too many authentication failures");
                put_str(&mut disc, b"");
                let _ = self.send_packet(&disc).await;
                bail!("too many auth failures from {peer}");
            }
        }
    }

    async fn send_auth_failure(&mut self, state: &Arc<Mutex<SshServerState>>) -> Result<()> {
        let methods = if state
            .lock()
            .map(|st| st.config.password_auth)
            .unwrap_or(true)
        {
            b"publickey,password".as_slice()
        } else {
            b"publickey".as_slice()
        };
        let mut fail = Vec::with_capacity(32);
        fail.push(SSH_MSG_USERAUTH_FAILURE);
        put_str(&mut fail, methods);
        fail.push(0); // partial_success = false
        self.send_packet(&fail).await
    }

    async fn send_channel_data(
        &mut self,
        peer_channel: u32,
        remote_max_pkt: u32,
        data: &[u8],
    ) -> Result<()> {
        let chunk_sz = (remote_max_pkt as usize).clamp(1024, 32768);
        for chunk in data.chunks(chunk_sz) {
            let mut pkt = Vec::with_capacity(9 + chunk.len());
            pkt.push(SSH_MSG_CHANNEL_DATA);
            put_u32(&mut pkt, peer_channel);
            put_str(&mut pkt, chunk);
            self.send_packet(&pkt).await?;
        }
        Ok(())
    }

    async fn send_exit_and_close(&mut self, peer_channel: u32, exit_code: u32) -> Result<()> {
        let mut status = Vec::with_capacity(32);
        status.push(SSH_MSG_CHANNEL_REQUEST);
        put_u32(&mut status, peer_channel);
        put_str(&mut status, b"exit-status");
        status.push(0); // want_reply = false
        put_u32(&mut status, exit_code);
        self.send_packet(&status).await?;

        let mut eof = Vec::with_capacity(5);
        eof.push(SSH_MSG_CHANNEL_EOF);
        put_u32(&mut eof, peer_channel);
        self.send_packet(&eof).await?;

        let mut close = Vec::with_capacity(5);
        close.push(SSH_MSG_CHANNEL_CLOSE);
        put_u32(&mut close, peer_channel);
        self.send_packet(&close).await?;

        // Drain peer's CHANNEL_CLOSE / DISCONNECT so OpenSSH exits cleanly without TCP RST.
        for _ in 0..8 {
            match self.recv_packet().await {
                Ok(p) if p.first().copied() == Some(SSH_MSG_CHANNEL_CLOSE) => break,
                Ok(_) => continue,
                Err(_) => break,
            }
        }
        Ok(())
    }
}

fn negotiate<'a>(client_csv: &str, server_list: &[&'a str]) -> Option<&'a str> {
    for c in client_csv.split(',') {
        let c = c.trim();
        for &s in server_list {
            if c == s {
                return Some(s);
            }
        }
    }
    None
}

fn derive_key(k_mpint: &[u8], h: &[u8], letter: u8, session_id: &[u8], needed: usize) -> Vec<u8> {
    let mut ctx = Context::new(&SHA256);
    ctx.update(k_mpint);
    ctx.update(h);
    ctx.update(&[letter]);
    ctx.update(session_id);
    let mut out = ctx.finish().as_ref().to_vec();
    while out.len() < needed {
        let mut c2 = Context::new(&SHA256);
        c2.update(k_mpint);
        c2.update(h);
        c2.update(&out);
        out.extend_from_slice(c2.finish().as_ref());
    }
    out.truncate(needed);
    out
}

// ── Interactive ANSI Line Editor for SSH PTY ─────────────────────────────────

struct LineEditor {
    buf: Vec<char>,
    cursor: usize,
    history: Vec<String>,
    hist_idx: Option<usize>,
    esc_state: EscState,
    pty: bool,
    repl_active: bool,
    paste_active: bool,
    last_was_cr: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EscState {
    Normal,
    Esc,
    Csi,
    Ss3,
}

enum LineAction {
    Submit(String),
    ClearScreen,
    Disconnect,
    TabComplete,
}

impl LineEditor {
    fn new(pty: bool) -> Self {
        Self {
            buf: Vec::new(),
            cursor: 0,
            history: Vec::new(),
            hist_idx: None,
            esc_state: EscState::Normal,
            pty,
            repl_active: false,
            paste_active: false,
            last_was_cr: false,
        }
    }

    fn prompt_str(&self) -> &'static str {
        if !self.pty {
            return "";
        }
        if self.paste_active {
            "\x1b[1;33mpaste │ \x1b[0m"
        } else if self.repl_active {
            "\x1b[1;36mhirsel-repl › \x1b[0m"
        } else {
            "\x1b[1;32mhirsel-sh › \x1b[0m"
        }
    }

    fn render_line(&self, out: &mut Vec<u8>) {
        if !self.pty {
            return;
        }
        out.extend_from_slice(b"\r\x1b[2K");
        out.extend_from_slice(self.prompt_str().as_bytes());
        let text: String = self.buf.iter().collect();
        out.extend_from_slice(text.as_bytes());
        let tail = self.buf.len().saturating_sub(self.cursor);
        if tail > 0 {
            out.extend_from_slice(format!("\x1b[{tail}D").as_bytes());
        }
    }

    fn feed(&mut self, bytes: &[u8], out: &mut Vec<u8>) -> Vec<LineAction> {
        let mut actions = Vec::new();
        let text = String::from_utf8_lossy(bytes);
        for ch in text.chars() {
            match self.esc_state {
                EscState::Esc => {
                    match ch {
                        '[' => self.esc_state = EscState::Csi,
                        'O' => self.esc_state = EscState::Ss3,
                        _ => self.esc_state = EscState::Normal,
                    }
                    continue;
                }
                EscState::Csi => {
                    if ch.is_ascii_digit() || ch == ';' {
                        // Track CSI parameter (e.g. ESC [ 3 ~ for Delete)
                        if ch == '3' {
                            // Delete key follows with '~'
                            if self.cursor < self.buf.len() {
                                self.buf.remove(self.cursor);
                                self.render_line(out);
                            }
                        }
                        continue;
                    }
                    self.esc_state = EscState::Normal;
                    match ch {
                        'A' => self.history_prev(out),
                        'B' => self.history_next(out),
                        'C' => {
                            if self.cursor < self.buf.len() {
                                self.cursor += 1;
                                self.render_line(out);
                            }
                        }
                        'D' => {
                            if self.cursor > 0 {
                                self.cursor -= 1;
                                self.render_line(out);
                            }
                        }
                        'H' => {
                            self.cursor = 0;
                            self.render_line(out);
                        }
                        'F' => {
                            self.cursor = self.buf.len();
                            self.render_line(out);
                        }
                        _ => {}
                    }
                    continue;
                }
                EscState::Ss3 => {
                    self.esc_state = EscState::Normal;
                    match ch {
                        'H' => {
                            self.cursor = 0;
                            self.render_line(out);
                        }
                        'F' => {
                            self.cursor = self.buf.len();
                            self.render_line(out);
                        }
                        _ => {}
                    }
                    continue;
                }
                EscState::Normal => {}
            }

            match ch {
                '\x1b' => {
                    self.last_was_cr = false;
                    self.esc_state = EscState::Esc;
                }
                '\r' | '\n' => {
                    if ch == '\n' && self.last_was_cr {
                        self.last_was_cr = false;
                        continue;
                    }
                    self.last_was_cr = ch == '\r';
                    if self.pty {
                        out.extend_from_slice(b"\r\n");
                    }
                    let line: String = self.buf.drain(..).collect();
                    self.cursor = 0;
                    self.hist_idx = None;
                    if self.paste_active {
                        actions.push(LineAction::Submit(line));
                    } else {
                        let trimmed = line.trim().to_string();
                        if !trimmed.is_empty() && self.history.last() != Some(&trimmed) {
                            self.history.push(trimmed.clone());
                            if self.history.len() > 200 {
                                self.history.remove(0);
                            }
                        }
                        actions.push(LineAction::Submit(trimmed));
                    }
                }
                '\x03' => {
                    self.last_was_cr = false;
                    // Ctrl-C: cancel paste mode, cancel line, or exit REPL if active & empty
                    if self.pty {
                        out.extend_from_slice(b"^C\r\n");
                    }
                    let was_empty = self.buf.is_empty();
                    self.buf.clear();
                    self.cursor = 0;
                    self.hist_idx = None;
                    if self.paste_active {
                        actions.push(LineAction::Submit(":cancel".to_string()));
                    } else if was_empty && self.repl_active {
                        actions.push(LineAction::Submit(":exit".to_string()));
                    } else {
                        self.render_line(out);
                    }
                }
                '\x04' => {
                    self.last_was_cr = false;
                    // Ctrl-D: finish `:paste`, exit REPL, or disconnect on empty line
                    if self.paste_active {
                        if !self.buf.is_empty() {
                            let line: String = self.buf.drain(..).collect();
                            self.cursor = 0;
                            actions.push(LineAction::Submit(line));
                        }
                        if self.pty {
                            out.extend_from_slice(b"\r\n");
                        }
                        actions.push(LineAction::Submit(":end".to_string()));
                    } else if self.buf.is_empty() {
                        if self.repl_active {
                            if self.pty {
                                out.extend_from_slice(b"\r\n");
                            }
                            actions.push(LineAction::Submit(":exit".to_string()));
                        } else {
                            actions.push(LineAction::Disconnect);
                        }
                    } else if self.cursor < self.buf.len() {
                        self.buf.remove(self.cursor);
                        self.render_line(out);
                    }
                }
                '\x7f' | '\x08' => {
                    if self.cursor > 0 {
                        self.cursor -= 1;
                        self.buf.remove(self.cursor);
                        self.render_line(out);
                    }
                }
                '\x01' => {
                    // Ctrl-A
                    self.cursor = 0;
                    self.render_line(out);
                }
                '\x05' => {
                    // Ctrl-E
                    self.cursor = self.buf.len();
                    self.render_line(out);
                }
                '\x15' => {
                    // Ctrl-U: kill to start
                    self.buf.drain(0..self.cursor);
                    self.cursor = 0;
                    self.render_line(out);
                }
                '\x0b' => {
                    // Ctrl-K: kill to end
                    self.buf.truncate(self.cursor);
                    self.render_line(out);
                }
                '\x17' => {
                    // Ctrl-W: delete previous word
                    while self.cursor > 0 && self.buf[self.cursor - 1] == ' ' {
                        self.cursor -= 1;
                        self.buf.remove(self.cursor);
                    }
                    while self.cursor > 0 && self.buf[self.cursor - 1] != ' ' {
                        self.cursor -= 1;
                        self.buf.remove(self.cursor);
                    }
                    self.render_line(out);
                }
                '\x0c' => {
                    // Ctrl-L: clear screen
                    actions.push(LineAction::ClearScreen);
                }
                '\t' => {
                    self.last_was_cr = false;
                    if self.paste_active {
                        for _ in 0..4 {
                            self.buf.insert(self.cursor, ' ');
                            self.cursor += 1;
                        }
                        self.render_line(out);
                    } else {
                        actions.push(LineAction::TabComplete);
                    }
                }
                c if !c.is_control() => {
                    self.last_was_cr = false;
                    self.buf.insert(self.cursor, c);
                    self.cursor += 1;
                    self.render_line(out);
                }
                _ => {}
            }
        }
        actions
    }

    fn history_prev(&mut self, out: &mut Vec<u8>) {
        if self.history.is_empty() {
            return;
        }
        let next = match self.hist_idx {
            None => self.history.len() - 1,
            Some(0) => 0,
            Some(i) => i - 1,
        };
        self.hist_idx = Some(next);
        self.buf = self.history[next].chars().collect();
        self.cursor = self.buf.len();
        self.render_line(out);
    }

    fn history_next(&mut self, out: &mut Vec<u8>) {
        let Some(idx) = self.hist_idx else {
            return;
        };
        if idx + 1 >= self.history.len() {
            self.hist_idx = None;
            self.buf.clear();
            self.cursor = 0;
        } else {
            let next = idx + 1;
            self.hist_idx = Some(next);
            self.buf = self.history[next].chars().collect();
            self.cursor = self.buf.len();
        }
        self.render_line(out);
    }
}

fn format_ssh_output(text: &str, pty: bool) -> String {
    if pty {
        text.replace('\n', "\r\n")
    } else {
        text.to_string()
    }
}

// ── Public Server Entrypoint ─────────────────────────────────────────────────

pub fn spawn_ssh_server(
    state: Arc<Mutex<SshServerState>>,
    tx: mpsc::UnboundedSender<ShellMsg>,
) {
    let port = state.lock().map(|s| s.port).unwrap_or(2222);
    let fp = state
        .lock()
        .map(|s| s.host_fingerprint.clone())
        .unwrap_or_default();

    fasync::Task::local(async move {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port);
        let listener = match fasync::net::TcpListener::bind(&addr) {
            Ok(l) => {
                info!("Hirsel-OS SSH-2.0 server listening on 0.0.0.0:{port} (host key {fp})");
                l
            }
            Err(e) => {
                warn!("Failed to bind SSH server on port {port}: {e:?}");
                return;
            }
        };
        let mut incoming = listener.accept_stream();
        while let Some(conn) = incoming.next().await {
            if let Ok((stream, peer)) = conn {
                let st = state.clone();
                let tx_conn = tx.clone();
                fasync::Task::local(async move {
                    if let Ok(mut g) = st.lock() {
                        g.total_connections += 1;
                        g.active_sessions += 1;
                    }
                    if let Err(e) = handle_ssh_conn(stream, peer, st.clone(), tx_conn).await {
                        info!("SSH session {peer} ended: {e:#}");
                    }
                    if let Ok(mut g) = st.lock() {
                        g.active_sessions = g.active_sessions.saturating_sub(1);
                    }
                })
                .detach();
            }
        }
    })
    .detach();
}

async fn exec_via_shell(
    tx: &mut mpsc::UnboundedSender<ShellMsg>,
    cmd: &str,
    cols: Option<usize>,
) -> Result<crate::shell::ShellExecResponse> {
    let (reply_tx, reply_rx) = oneshot::channel();
    tx.unbounded_send(ShellMsg::ShellExec {
        cmd: cmd.to_string(),
        cols,
        reply: Some(reply_tx),
    })
    .map_err(|_| anyhow!("shell dispatch channel closed"))?;
    reply_rx
        .await
        .map_err(|_| anyhow!("shell command cancelled"))
}

async fn list_completions(tx: &mut mpsc::UnboundedSender<ShellMsg>) -> Vec<String> {
    let mut items: Vec<String> = [
        "help", "ps", "mem", "cpu", "fs", "net", "rooms", "scale", "board", "tree", "apps",
        "audit", "egress", "sys", "hirsel", "repl", "units", "unit", "which", "spawn",
        "instances", "send", "move", "close", "wm", "devices", "lspci", "lsusb", "hw", "ssh", "def", "undef",
        "defs", "history", "clear", "echo", "js", "agent", "vm", "acp", "ask", "source", "run",
        "rollback", "exit",
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect();

    let (rtx, rrx) = oneshot::channel();
    if tx.unbounded_send(ShellMsg::UnitsList { reply: rtx }).is_ok()
        && let Ok(val) = rrx.await
        && let Some(arr) = val.get("units").and_then(|v| v.as_array())
    {
        for u in arr {
            if let Some(name) = u.get("name").and_then(|v| v.as_str()) {
                items.push(name.to_string());
            }
        }
    }
    items.sort();
    items.dedup();
    items
}

async fn handle_ssh_conn(
    stream: fasync::net::TcpStream,
    peer: SocketAddr,
    state: Arc<Mutex<SshServerState>>,
    mut tx: mpsc::UnboundedSender<ShellMsg>,
) -> Result<()> {
    let mut conn = SshConn::new(stream);
    conn.exchange_banners().await?;
    conn.perform_kex(&state, None).await?;
    let user = conn.authenticate(&state, peer, &mut tx).await?;
    info!("SSH authenticated `{user}` from {peer}");

    let mut peer_channel: Option<u32> = None;
    let mut remote_max_pkt: u32 = LOCAL_MAX_PACKET;
    let mut pty_enabled = false;
    let mut pty_cols: usize = 120;
    let mut _pty_rows: usize = 24;
    let mut shell_started = false;
    let mut editor = LineEditor::new(false);

    loop {
        let pkt = conn.recv_packet().await?;
        match pkt[0] {
            SSH_MSG_KEXINIT => {
                conn.perform_kex(&state, Some(pkt)).await?;
            }
            SSH_MSG_GLOBAL_REQUEST => {
                let mut r = SshReader::new(&pkt[1..]);
                let _name = r.read_string()?;
                let want_reply = r.read_bool()?;
                if want_reply {
                    conn.send_packet(&[SSH_MSG_REQUEST_FAILURE]).await?;
                }
            }
            SSH_MSG_CHANNEL_OPEN => {
                let mut r = SshReader::new(&pkt[1..]);
                let ctype = r.read_string()?;
                let sender_ch = r.read_u32()?;
                let _init_win = r.read_u32()?;
                let max_pkt = r.read_u32()?;
                if ctype == "session" && peer_channel.is_none() {
                    peer_channel = Some(sender_ch);
                    remote_max_pkt = max_pkt.clamp(1024, 32768);
                    let mut conf = Vec::with_capacity(17);
                    conf.push(SSH_MSG_CHANNEL_OPEN_CONFIRMATION);
                    put_u32(&mut conf, sender_ch);
                    put_u32(&mut conf, 0); // local channel id = 0
                    put_u32(&mut conf, LOCAL_WINDOW_INITIAL);
                    put_u32(&mut conf, LOCAL_MAX_PACKET);
                    conn.send_packet(&conf).await?;
                } else {
                    let mut fail = Vec::with_capacity(32);
                    fail.push(SSH_MSG_CHANNEL_OPEN_FAILURE);
                    put_u32(&mut fail, sender_ch);
                    put_u32(&mut fail, 3); // SSH_OPEN_UNKNOWN_CHANNEL_TYPE
                    put_str(&mut fail, b"only single session channel is supported");
                    put_str(&mut fail, b"");
                    conn.send_packet(&fail).await?;
                }
            }
            SSH_MSG_CHANNEL_REQUEST => {
                let mut r = SshReader::new(&pkt[1..]);
                let _recipient = r.read_u32()?;
                let req_type = r.read_string()?;
                let want_reply = r.read_bool()?;
                let Some(pch) = peer_channel else {
                    continue;
                };

                match req_type.as_str() {
                    "pty-req" => {
                        pty_enabled = true;
                        editor.pty = true;
                        // RFC 4254 §6.2: string TERM, uint32 width_chars, uint32 height_rows, ...
                        if let Ok(_term) = r.read_string() {
                            if let Ok(w) = r.read_u32() {
                                if w > 0 {
                                    pty_cols = (w as usize).clamp(32, 320);
                                }
                            }
                            if let Ok(h) = r.read_u32() {
                                if h > 0 {
                                    _pty_rows = (h as usize).clamp(8, 200);
                                }
                            }
                        }
                        if want_reply {
                            let mut ok = Vec::with_capacity(5);
                            ok.push(SSH_MSG_CHANNEL_SUCCESS);
                            put_u32(&mut ok, pch);
                            conn.send_packet(&ok).await?;
                        }
                    }
                    "window-change" => {
                        // RFC 4254 §6.7: uint32 width_chars, uint32 height_rows, ...
                        if let Ok(w) = r.read_u32() {
                            if w > 0 {
                                pty_cols = (w as usize).clamp(32, 320);
                            }
                        }
                        if let Ok(h) = r.read_u32() {
                            if h > 0 {
                                _pty_rows = (h as usize).clamp(8, 200);
                            }
                        }
                        if want_reply {
                            let mut ok = Vec::with_capacity(5);
                            ok.push(SSH_MSG_CHANNEL_SUCCESS);
                            put_u32(&mut ok, pch);
                            conn.send_packet(&ok).await?;
                        }
                    }
                    "env" => {
                        if want_reply {
                            let mut ok = Vec::with_capacity(5);
                            ok.push(SSH_MSG_CHANNEL_SUCCESS);
                            put_u32(&mut ok, pch);
                            conn.send_packet(&ok).await?;
                        }
                    }
                    "exec" => {
                        let cmd = r.read_string()?;
                        if want_reply {
                            let mut ok = Vec::with_capacity(5);
                            ok.push(SSH_MSG_CHANNEL_SUCCESS);
                            put_u32(&mut ok, pch);
                            conn.send_packet(&ok).await?;
                        }
                        let _ = tx.unbounded_send(ShellMsg::AuditEvent {
                            entry: format!("ssh EXEC {user}: {cmd}"),
                        });
                        let res = exec_via_shell(&mut tx, &cmd, Some(pty_cols)).await?;
                        let mut out = format_ssh_output(&res.table, pty_enabled);
                        if !out.is_empty() && !out.ends_with('\n') {
                            out.push_str(if pty_enabled { "\r\n" } else { "\n" });
                        }
                        if !out.is_empty() {
                            conn.send_channel_data(pch, remote_max_pkt, out.as_bytes())
                                .await?;
                        }
                        conn.send_exit_and_close(pch, if res.ok { 0 } else { 1 })
                            .await?;
                        return Ok(());
                    }
                    "shell" => {
                        shell_started = true;
                        editor.pty = pty_enabled;
                        if want_reply {
                            let mut ok = Vec::with_capacity(5);
                            ok.push(SSH_MSG_CHANNEL_SUCCESS);
                            put_u32(&mut ok, pch);
                            conn.send_packet(&ok).await?;
                        }
                        let fp = state
                            .lock()
                            .map(|s| s.host_fingerprint.clone())
                            .unwrap_or_default();
                        if pty_enabled {
                            let banner = format!(
                                "\x1b[1;32m● Hirsel-OS SSH\x1b[0m  \x1b[2m({user} · {fp})\x1b[0m\r\n\
                                 \x1b[2m  Interactive hirsel-sh & hirsel-repl · type 'help', 'repl', 'units', or 'exit'\x1b[0m\r\n\r\n{}",
                                editor.prompt_str()
                            );
                            conn.send_channel_data(pch, remote_max_pkt, banner.as_bytes())
                                .await?;
                        }
                    }
                    _ => {
                        if want_reply {
                            let mut fail = Vec::with_capacity(5);
                            fail.push(SSH_MSG_CHANNEL_FAILURE);
                            put_u32(&mut fail, pch);
                            conn.send_packet(&fail).await?;
                        }
                    }
                }
            }
            SSH_MSG_CHANNEL_DATA => {
                if !shell_started {
                    continue;
                }
                let Some(pch) = peer_channel else {
                    continue;
                };
                let mut r = SshReader::new(&pkt[1..]);
                let _recipient = r.read_u32()?;
                let data = r.read_bytes()?.to_vec();

                // Replenish client's send window
                let mut adj = Vec::with_capacity(9);
                adj.push(SSH_MSG_CHANNEL_WINDOW_ADJUST);
                put_u32(&mut adj, pch);
                put_u32(&mut adj, data.len() as u32);
                conn.send_packet(&adj).await?;

                let mut echo = Vec::new();
                let actions = editor.feed(&data, &mut echo);
                if !echo.is_empty() {
                    conn.send_channel_data(pch, remote_max_pkt, &echo).await?;
                }

                for act in actions {
                    match act {
                        LineAction::Disconnect => {
                            if pty_enabled {
                                conn.send_channel_data(pch, remote_max_pkt, b"\r\nlogout\r\n")
                                    .await?;
                            }
                            conn.send_exit_and_close(pch, 0).await?;
                            return Ok(());
                        }
                        LineAction::ClearScreen => {
                            let mut clr = b"\x1b[2J\x1b[H".to_vec();
                            editor.render_line(&mut clr);
                            conn.send_channel_data(pch, remote_max_pkt, &clr).await?;
                        }
                        LineAction::TabComplete => {
                            let prefix: String = editor.buf.iter().collect();
                            if !prefix.is_empty() && !prefix.contains(' ') {
                                let cands = list_completions(&mut tx).await;
                                let matches: Vec<&String> =
                                    cands.iter().filter(|c| c.starts_with(&prefix)).collect();
                                if matches.len() == 1 {
                                    editor.buf = matches[0].chars().collect();
                                    editor.cursor = editor.buf.len();
                                    let mut out = Vec::new();
                                    editor.render_line(&mut out);
                                    conn.send_channel_data(pch, remote_max_pkt, &out).await?;
                                } else if matches.len() > 1 && pty_enabled {
                                    let list = matches
                                        .iter()
                                        .map(|s| s.as_str())
                                        .collect::<Vec<_>>()
                                        .join("  ");
                                    let mut out = format!("\r\n\x1b[2m{list}\x1b[0m\r\n").into_bytes();
                                    editor.render_line(&mut out);
                                    conn.send_channel_data(pch, remote_max_pkt, &out).await?;
                                }
                            }
                        }
                        LineAction::Submit(cmd) => {
                            if cmd.is_empty() && !editor.paste_active {
                                if pty_enabled {
                                    conn.send_channel_data(
                                        pch,
                                        remote_max_pkt,
                                        editor.prompt_str().as_bytes(),
                                    )
                                    .await?;
                                }
                                continue;
                            }
                            if !editor.repl_active
                                && !editor.paste_active
                                && matches!(cmd.as_str(), "exit" | "logout" | "quit")
                            {
                                if pty_enabled {
                                    conn.send_channel_data(pch, remote_max_pkt, b"logout\r\n")
                                        .await?;
                                }
                                conn.send_exit_and_close(pch, 0).await?;
                                return Ok(());
                            }
                            if !editor.repl_active && !editor.paste_active && cmd == "clear" && pty_enabled {
                                let _ = exec_via_shell(&mut tx, "clear", Some(pty_cols)).await;
                                let out = format!("\x1b[2J\x1b[H{}", editor.prompt_str());
                                conn.send_channel_data(pch, remote_max_pkt, out.as_bytes())
                                    .await?;
                                continue;
                            }

                            let res = exec_via_shell(&mut tx, &cmd, Some(pty_cols)).await?;
                            editor.repl_active = res.repl_active;
                            editor.paste_active = res.paste_active;
                            let mut out = String::new();
                            if !res.table.is_empty() {
                                if pty_enabled && !res.ok {
                                    out.push_str("\x1b[31m");
                                    out.push_str(&format_ssh_output(&res.table, true));
                                    out.push_str("\x1b[0m\r\n");
                                } else {
                                    out.push_str(&format_ssh_output(&res.table, pty_enabled));
                                    out.push_str(if pty_enabled { "\r\n" } else { "\n" });
                                }
                            }
                            if pty_enabled {
                                out.push_str(editor.prompt_str());
                            }
                            conn.send_channel_data(pch, remote_max_pkt, out.as_bytes())
                                .await?;
                        }
                    }
                }
            }
            SSH_MSG_CHANNEL_EOF | SSH_MSG_CHANNEL_CLOSE => {
                if let Some(pch) = peer_channel {
                    let _ = conn.send_exit_and_close(pch, 0).await;
                }
                return Ok(());
            }
            SSH_MSG_CHANNEL_WINDOW_ADJUST => {}
            other => {
                warn!("SSH ignoring unhandled message type {other}");
                let mut u = Vec::with_capacity(5);
                u.push(SSH_MSG_UNIMPLEMENTED);
                put_u32(&mut u, 0);
                let _ = conn.send_packet(&u).await;
            }
        }
    }
}
