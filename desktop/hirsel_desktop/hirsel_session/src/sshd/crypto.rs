use anyhow::{Result, anyhow, bail};
use base64::Engine as _;
use ring::aead::{AES_128_GCM, AES_256_GCM, LessSafeKey, Nonce, UnboundKey};
use ring::digest::{Context, SHA256, digest};

pub(super) fn extract_ed25519_raw(pub_blob: &[u8]) -> Result<[u8; 32]> {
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

pub(super) fn encode_ed25519_pub_blob(pubkey32: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    put_str(&mut out, b"ssh-ed25519");
    put_str(&mut out, pubkey32);
    out
}

pub(super) fn ssh_fingerprint(pub_blob: &[u8]) -> String {
    let d = digest(&SHA256, pub_blob);
    let b64 = base64::engine::general_purpose::STANDARD_NO_PAD.encode(d.as_ref());
    format!("SHA256:{b64}")
}

pub(super) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub(super) fn hash_password(salt_hex: &str, password: &str) -> String {
    let mut ctx = Context::new(&SHA256);
    ctx.update(salt_hex.as_bytes());
    ctx.update(b":");
    ctx.update(password.as_bytes());
    hex_encode(ctx.finish().as_ref())
}

pub(super) fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

// ── SSH Binary Wire Encoding / Decoding ──────────────────────────────────────

pub(super) fn put_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_be_bytes());
}

pub(super) fn put_str(buf: &mut Vec<u8>, data: &[u8]) {
    put_u32(buf, data.len() as u32);
    buf.extend_from_slice(data);
}

pub(super) fn put_mpint(buf: &mut Vec<u8>, raw: &[u8]) -> Result<()> {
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

pub(super) struct SshReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> SshReader<'a> {
    pub(super) fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    pub(super) fn read_u8(&mut self) -> Result<u8> {
        if self.pos >= self.buf.len() {
            bail!("unexpected EOF reading u8");
        }
        let v = self.buf[self.pos];
        self.pos += 1;
        Ok(v)
    }

    pub(super) fn read_bool(&mut self) -> Result<bool> {
        Ok(self.read_u8()? != 0)
    }

    pub(super) fn read_u32(&mut self) -> Result<u32> {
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

    pub(super) fn read_bytes(&mut self) -> Result<&'a [u8]> {
        let len = self.read_u32()? as usize;
        if self.pos + len > self.buf.len() {
            bail!("unexpected EOF reading {len} bytes");
        }
        let s = &self.buf[self.pos..self.pos + len];
        self.pos += len;
        Ok(s)
    }

    pub(super) fn read_string(&mut self) -> Result<String> {
        let b = self.read_bytes()?;
        Ok(String::from_utf8_lossy(b).into_owned())
    }

    pub(super) fn skip(&mut self, n: usize) -> Result<()> {
        if self.pos + n > self.buf.len() {
            bail!("unexpected EOF skipping {n} bytes");
        }
        self.pos += n;
        Ok(())
    }
}

// ── AES-GCM Cipher (OpenSSH aes256-gcm@openssh.com / aes128-gcm@openssh.com) ──

#[derive(Clone, Copy, Debug)]
pub(super) enum GcmKind {
    Aes256,
    Aes128,
}

impl GcmKind {
    pub(super) fn key_len(self) -> usize {
        match self {
            GcmKind::Aes256 => 32,
            GcmKind::Aes128 => 16,
        }
    }
}

pub(super) struct GcmState {
    pub(super) key: LessSafeKey,
    iv: [u8; 12],
}

impl GcmState {
    pub(super) fn new(kind: GcmKind, key_bytes: &[u8], iv_bytes: &[u8]) -> Result<Self> {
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

    pub(super) fn next_nonce(&mut self) -> Nonce {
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


pub(super) fn negotiate<'a>(client_csv: &str, server_list: &[&'a str]) -> Option<&'a str> {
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

pub(super) fn derive_key(k_mpint: &[u8], h: &[u8], letter: u8, session_id: &[u8], needed: usize) -> Vec<u8> {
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

