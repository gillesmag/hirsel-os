mod crypto;
mod line_editor;
mod transport;

use crypto::{
    SshReader, ct_eq, encode_ed25519_pub_blob, extract_ed25519_raw, hash_password, hex_encode, put_str,
    put_u32, ssh_fingerprint,
};
use line_editor::{LineAction, LineEditor, format_ssh_output};
use transport::SshConn;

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
use futures::StreamExt;
use log::{info, warn};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{Ed25519KeyPair, KeyPair};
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
