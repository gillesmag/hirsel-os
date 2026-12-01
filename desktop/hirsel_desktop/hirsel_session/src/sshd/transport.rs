use super::crypto::{
    GcmKind, GcmState, SshReader, derive_key, negotiate, put_mpint, put_str, put_u32,
};
use super::{
    SERVER_BANNER, SSH_MSG_CHANNEL_CLOSE, SSH_MSG_CHANNEL_DATA, SSH_MSG_CHANNEL_EOF,
    SSH_MSG_CHANNEL_REQUEST, SSH_MSG_DEBUG, SSH_MSG_DISCONNECT, SSH_MSG_IGNORE, SSH_MSG_KEXINIT,
    SSH_MSG_KEX_ECDH_INIT, SSH_MSG_KEX_ECDH_REPLY, SSH_MSG_NEWKEYS, SSH_MSG_SERVICE_ACCEPT,
    SSH_MSG_SERVICE_REQUEST, SSH_MSG_USERAUTH_FAILURE, SSH_MSG_USERAUTH_PK_OK,
    SSH_MSG_USERAUTH_REQUEST, SSH_MSG_USERAUTH_SUCCESS, SshServerState,
};
use crate::ShellMsg;
use anyhow::{Result, anyhow, bail};
use fuchsia_async as fasync;
use futures::channel::mpsc;
use futures::io::{AsyncReadExt, AsyncWriteExt};
use ring::aead::Aad;
use ring::agreement::{EphemeralPrivateKey, UnparsedPublicKey, X25519, agree_ephemeral};
use ring::digest::{SHA256, digest};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::ED25519;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

pub(super) struct SshConn {
    stream: fasync::net::TcpStream,
    rng: SystemRandom,
    v_c: Vec<u8>,
    session_id: Option<Vec<u8>>,
    dec: Option<GcmState>,
    enc: Option<GcmState>,
}

impl SshConn {
    pub(super) fn new(stream: fasync::net::TcpStream) -> Self {
        Self {
            stream,
            rng: SystemRandom::new(),
            v_c: Vec::new(),
            session_id: None,
            dec: None,
            enc: None,
        }
    }

    pub(super) async fn exchange_banners(&mut self) -> Result<()> {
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

    pub(super) async fn send_packet(&mut self, payload: &[u8]) -> Result<()> {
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

    pub(super) async fn recv_packet(&mut self) -> Result<Vec<u8>> {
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

    pub(super) fn build_kexinit(&self) -> Result<Vec<u8>> {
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

    pub(super) async fn perform_kex(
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

    pub(super) async fn authenticate(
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

    pub(super) async fn send_auth_failure(&mut self, state: &Arc<Mutex<SshServerState>>) -> Result<()> {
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

    pub(super) async fn send_channel_data(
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

    pub(super) async fn send_exit_and_close(&mut self, peer_channel: u32, exit_code: u32) -> Result<()> {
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

