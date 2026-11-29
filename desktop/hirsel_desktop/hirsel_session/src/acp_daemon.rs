// Native Hirsel-OS ACP Layer & Automatic Tiered Token Broker (`hirsel_acp.cm`).
//
// Serves two private FIDL protocols to `hirsel_shell.cm`:
//   - `fuchsia.hirsel.acp.Bus`: full ACP JSON-RPC 2.0 multiplexer across Codex, Antigravity,
//     and Claude Code (running inside per-provider Tier-2 Linux MicroVMs via `hirsel-vm-host`
//     with automatic pure-Zircon `egress_gw.cm` streaming SSE fallback).
//   - `fuchsia.hirsel.acp.TokenBroker`: automatic tiered token pool (`fast`, `balanced`,
//     `code`, `reasoning`) so OS features (`hirsel-sh`, Figments inline Hirsel editor,
//     Activity Manager, `hirsel-agent`, and `os@1` Hirsel scripts) draw tokens without
//     ever touching credentials.

use anyhow::{Context, Result, anyhow};
use fidl::endpoints::Proxy;
use fidl_fuchsia_hirsel_acp::{
    BusRequest, BusRequestStream, TokenBrokerRequest, TokenBrokerRequestStream,
};
use fidl_fuchsia_hirsel_egress as fegress;
use fidl_fuchsia_io as fio;
use fidl_fuchsia_kernel as fkernel;
use fuchsia_async as fasync;
use fuchsia_component::client::connect_to_protocol;
use fuchsia_component::server::ServiceFs;
use fuchsia_runtime::{HandleInfo, HandleType, job_default};
use futures::channel::oneshot;
use futures::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, StreamExt, TryStreamExt, io::BufReader};
use log::{info, warn};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use zx::Task;

const ACP_CONFIG_PATH: &str = "/data/acp_config.json";
const ACP_SESSIONS_PATH: &str = "/data/acp_sessions.json";

#[derive(Clone, Debug, Serialize, Deserialize)]
struct TierRoute {
    provider: String,
    model: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct AcpConfig {
    approval_mode: String, // "read-only" | "supervised" | "auto-apps"
    auto_tier_tokens: bool,
    daily_budget_micros: u64,
    tiers: HashMap<String, Vec<TierRoute>>,
}

impl Default for AcpConfig {
    fn default() -> Self {
        let mut tiers = HashMap::new();
        tiers.insert(
            "fast".into(),
            vec![
                TierRoute { provider: "antigravity".into(), model: "gemini-2.5-flash".into() },
                TierRoute { provider: "claude-code".into(), model: "claude-haiku-4-5".into() },
                TierRoute { provider: "codex".into(), model: "gpt-4.1-mini".into() },
            ],
        );
        tiers.insert(
            "balanced".into(),
            vec![
                TierRoute { provider: "claude-code".into(), model: "claude-sonnet-4-5".into() },
                TierRoute { provider: "antigravity".into(), model: "gemini-2.5-pro".into() },
                TierRoute { provider: "codex".into(), model: "gpt-4.1".into() },
            ],
        );
        tiers.insert(
            "code".into(),
            vec![
                TierRoute { provider: "codex".into(), model: "gpt-5-codex".into() },
                TierRoute { provider: "claude-code".into(), model: "claude-sonnet-4-5".into() },
                TierRoute { provider: "antigravity".into(), model: "gemini-2.5-pro".into() },
            ],
        );
        tiers.insert(
            "reasoning".into(),
            vec![
                TierRoute { provider: "antigravity".into(), model: "gemini-2.5-pro".into() },
                TierRoute { provider: "claude-code".into(), model: "claude-opus-4-1".into() },
                TierRoute { provider: "codex".into(), model: "o3".into() },
            ],
        );
        Self {
            approval_mode: "auto-apps".into(),
            auto_tier_tokens: true,
            daily_budget_micros: 5_000_000,
            tiers,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct AcpMessage {
    role: String,
    text: String,
    ts_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct AcpSession {
    id: String,
    provider: String,
    model: String,
    mode: String,
    cwd: String,
    created_ms: u64,
    active_turn: bool,
    messages: Vec<AcpMessage>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct ProviderUsage {
    requests: u64,
    input_tokens: u64,
    output_tokens: u64,
    cost_micros: u64,
    last_tok_per_sec: f64,
}

#[derive(Clone, Debug, Serialize)]
struct ProviderInfo {
    id: String,
    display_name: String,
    vendor: String,
    vm_name: String,
    cli_command: String,
    egress_host: String,
    models: Vec<String>,
    default_model: String,
    vm_state: String,
    vm_koid: u64,
    vm_note: String,
    sealed_key_live: bool,
    active_backend: String,
    usage: ProviderUsage,
}

struct RunningProviderVm {
    _job: zx::Job,
    process: zx::Process,
    koid: u64,
    stdin: Arc<futures::lock::Mutex<fasync::Socket>>,
    pending_rpc: Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>,
    ready: Arc<Mutex<bool>>,
    last_logs: Arc<Mutex<Vec<String>>>,
}

struct StreamSub {
    session_filter: String,
    socket: zx::Socket,
}

struct AcpState {
    config: AcpConfig,
    providers: HashMap<String, ProviderInfo>,
    vms: HashMap<String, Arc<RunningProviderVm>>,
    sessions: HashMap<String, AcpSession>,
    caller_usage: HashMap<String, ProviderUsage>,
    subscribers: Vec<StreamSub>,
    sas_locked: bool,
    killed: bool,
    next_session_seq: u64,
    next_rpc_seq: u64,
    boot_instant: Instant,
    hypervisor_supported: bool,
    hypervisor_note: String,
    egress: fegress::GatewayProxy,
}

fn b64_encode(input: &[u8]) -> String {
    const TBL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = if chunk.len() > 1 { chunk[1] } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] } else { 0 };
        out.push(TBL[(b0 >> 2) as usize] as char);
        out.push(TBL[(((b0 & 3) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TBL[(((b1 & 0xf) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TBL[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn b64_decode(s: &str) -> Vec<u8> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes: Vec<u8> = s.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for chunk in bytes.chunks(4) {
        if chunk.len() < 2 {
            break;
        }
        let Some(v0) = val(chunk[0]) else { break };
        let Some(v1) = val(chunk[1]) else { break };
        out.push((v0 << 2) | (v1 >> 4));
        if chunk.len() > 2 && chunk[2] != b'=' {
            if let Some(v2) = val(chunk[2]) {
                out.push((v1 << 4) | (v2 >> 2));
                if chunk.len() > 3 && chunk[3] != b'=' {
                    if let Some(v3) = val(chunk[3]) {
                        out.push((v2 << 6) | v3);
                    }
                }
            }
        }
    }
    out
}

fn load_config() -> AcpConfig {
    std::fs::read_to_string(ACP_CONFIG_PATH)
        .ok()
        .and_then(|raw| serde_json::from_str::<AcpConfig>(&raw).ok())
        .unwrap_or_default()
}

fn save_config(cfg: &AcpConfig) {
    if let Ok(json) = serde_json::to_string_pretty(cfg) {
        let _ = std::fs::write(ACP_CONFIG_PATH, json);
    }
}

fn load_sessions() -> HashMap<String, AcpSession> {
    std::fs::read_to_string(ACP_SESSIONS_PATH)
        .ok()
        .and_then(|raw| serde_json::from_str::<HashMap<String, AcpSession>>(&raw).ok())
        .unwrap_or_default()
}

fn save_sessions(sessions: &HashMap<String, AcpSession>) {
    if let Ok(json) = serde_json::to_string_pretty(sessions) {
        let _ = std::fs::write(ACP_SESSIONS_PATH, json);
    }
}

fn default_providers() -> HashMap<String, ProviderInfo> {
    let mut m = HashMap::new();
    m.insert(
        "codex".into(),
        ProviderInfo {
            id: "codex".into(),
            display_name: "Codex (OpenAI)".into(),
            vendor: "openai".into(),
            vm_name: "vm-codex".into(),
            cli_command: "codex-acp".into(),
            egress_host: "api.openai.com".into(),
            models: vec!["gpt-5-codex".into(), "gpt-4.1".into(), "gpt-4.1-mini".into(), "o3".into()],
            default_model: "gpt-5-codex".into(),
            vm_state: "stopped".into(),
            vm_koid: 0,
            vm_note: "idle (run `acp boot codex` to launch MicroVM)".into(),
            sealed_key_live: false,
            active_backend: "unconfigured".into(),
            usage: ProviderUsage::default(),
        },
    );
    m.insert(
        "antigravity".into(),
        ProviderInfo {
            id: "antigravity".into(),
            display_name: "Antigravity (Google)".into(),
            vendor: "google".into(),
            vm_name: "vm-antigravity".into(),
            cli_command: "antigravity-acp".into(),
            egress_host: "generativelanguage.googleapis.com".into(),
            models: vec!["gemini-2.5-pro".into(), "gemini-2.5-flash".into()],
            default_model: "gemini-2.5-pro".into(),
            vm_state: "stopped".into(),
            vm_koid: 0,
            vm_note: "idle (run `acp boot antigravity` to launch MicroVM)".into(),
            sealed_key_live: false,
            active_backend: "unconfigured".into(),
            usage: ProviderUsage::default(),
        },
    );
    m.insert(
        "claude-code".into(),
        ProviderInfo {
            id: "claude-code".into(),
            display_name: "Claude Code (Anthropic)".into(),
            vendor: "anthropic".into(),
            vm_name: "vm-claude".into(),
            cli_command: "claude-code-acp".into(),
            egress_host: "api.anthropic.com".into(),
            models: vec![
                "claude-sonnet-4-5".into(),
                "claude-opus-4-1".into(),
                "claude-haiku-4-5".into(),
            ],
            default_model: "claude-sonnet-4-5".into(),
            vm_state: "stopped".into(),
            vm_koid: 0,
            vm_note: "idle (run `acp boot claude-code` to launch MicroVM)".into(),
            sealed_key_live: false,
            active_backend: "unconfigured".into(),
            usage: ProviderUsage::default(),
        },
    );
    m
}

fn canonical_provider_id(name: &str) -> Option<&'static str> {
    match name.trim().to_ascii_lowercase().as_str() {
        "codex" | "openai" | "vm-codex" => Some("codex"),
        "antigravity" | "gemini" | "google" | "vm-antigravity" => Some("antigravity"),
        "claude" | "claude-code" | "anthropic" | "vm-claude" => Some("claude-code"),
        _ => None,
    }
}

fn estimate_tokens(text: &str) -> u64 {
    ((text.len() as u64).saturating_add(3)) / 4
}

fn estimate_cost_micros(provider: &str, in_tok: u64, out_tok: u64) -> u64 {
    let (in_per_m, out_per_m) = match provider {
        "claude-code" => (3_000_000u64, 15_000_000u64),
        "codex" => (2_500_000u64, 10_000_000u64),
        "antigravity" => (1_250_000u64, 5_000_000u64),
        _ => (2_000_000u64, 8_000_000u64),
    };
    (in_tok.saturating_mul(in_per_m) + out_tok.saturating_mul(out_per_m)) / 1_000_000
}

fn broadcast_event(state: &mut AcpState, session_id: &str, payload: &Value) {
    let line = format!("{}\n", payload);
    let bytes = line.as_bytes();
    state.subscribers.retain(|sub| {
        if !sub.session_filter.is_empty() && sub.session_filter != session_id {
            return true;
        }
        match sub.socket.write(bytes) {
            Ok(_) | Err(zx::Status::SHOULD_WAIT) => true,
            Err(_) => false,
        }
    });
}

async fn refresh_sealed_keys(state: &Arc<Mutex<AcpState>>) {
    let gw = { state.lock().unwrap().egress.clone() };
    let Ok(raw) = gw.list_secrets().await else { return };
    let Ok(v) = serde_json::from_str::<Value>(&raw) else { return };
    let Some(list) = v["secrets"].as_array() else { return };
    let mut live_hosts = HashMap::<String, bool>::new();
    for item in list {
        if let Some(h) = item["host"].as_str() {
            let live = item["live"].as_bool().unwrap_or(false);
            live_hosts.insert(h.to_string(), live);
        }
    }
    let mut st = state.lock().unwrap();
    for p in st.providers.values_mut() {
        p.sealed_key_live = *live_hosts.get(&p.egress_host).unwrap_or(&false);
        p.active_backend = if p.vm_state == "ready" {
            "microvm_acp".into()
        } else if p.sealed_key_live {
            "egress_direct".into()
        } else if p.vm_state == "booting" {
            "microvm_booting".into()
        } else {
            "unconfigured".into()
        };
    }
}

fn write_all_zx(sock: &zx::Socket, mut data: &[u8]) {
    while !data.is_empty() {
        match sock.write(data) {
            Ok(0) => break,
            Ok(n) => data = &data[n..],
            Err(zx::Status::SHOULD_WAIT) => std::thread::sleep(Duration::from_millis(2)),
            Err(_) => break,
        }
    }
}

/// Spawns a dedicated Tier-2 Linux MicroVM (`vm-codex`, `vm-claude`, `vm-antigravity`)
/// via `/pkg/bin/hirsel-vm-host` inside an isolated child Zircon Job.
async fn boot_provider_vm(state: &Arc<Mutex<AcpState>>, provider_id: &str) -> Result<Value> {
    let Some(pid) = canonical_provider_id(provider_id) else {
        return Err(anyhow!("unknown provider '{provider_id}'"));
    };
    let (vm_name, cli_cmd) = {
        let st = state.lock().unwrap();
        if let Some(existing) = st.vms.get(pid) {
            let ready = *existing.ready.lock().unwrap();
            return Ok(json!({
                "ok": true,
                "provider": pid,
                "vm_name": st.providers[pid].vm_name,
                "vm_state": if ready { "ready" } else { "booting" },
                "vm_koid": existing.koid,
                "note": "MicroVM already running"
            }));
        }
        let p = &st.providers[pid];
        (p.vm_name.clone(), p.cli_command.clone())
    };

    if !std::path::Path::new("/pkg/bin/hirsel-vm-host").exists() {
        let note = "hirsel-vm-host binary not present in package; using direct egress_gw fallback";
        let mut st = state.lock().unwrap();
        if let Some(p) = st.providers.get_mut(pid) {
            p.vm_state = "unavailable".into();
            p.vm_note = note.into();
        }
        return Ok(json!({
            "ok": false,
            "provider": pid,
            "vm_name": vm_name,
            "vm_state": "unavailable",
            "reason": note
        }));
    }

    let hyp_proxy = connect_to_protocol::<fkernel::HypervisorResourceMarker>()
        .context("connect HypervisorResource")?;
    let hyp_res = match hyp_proxy.get().await {
        Ok(h) => h,
        Err(e) => {
            let note = format!("HypervisorResource unavailable ({e}); using egress_gw fallback");
            let mut st = state.lock().unwrap();
            if let Some(p) = st.providers.get_mut(pid) {
                p.vm_state = "unavailable".into();
                p.vm_note = note.clone();
            }
            return Ok(json!({
                "ok": false,
                "provider": pid,
                "vm_name": vm_name,
                "vm_state": "unavailable",
                "reason": note
            }));
        }
    };
    let vmex_proxy = connect_to_protocol::<fkernel::VmexResourceMarker>()
        .context("connect VmexResource")?;
    let vmex_res = vmex_proxy.get().await.context("VmexResource.get()")?;

    let job = job_default()
        .create_child_job()
        .with_context(|| format!("create child job for {vm_name}"))?;
    let (stdin_host, stdin_child) = zx::Socket::create_stream();
    let (stdout_host, stdout_child) = zx::Socket::create_stream();

    let pkg_dir = fuchsia_fs::directory::open_in_namespace(
        "/pkg",
        fio::PERM_READABLE | fio::PERM_EXECUTABLE,
    )
    .context("open /pkg for provider MicroVM")?;
    let pkg_chan = pkg_dir
        .into_client_end()
        .map_err(|_| anyhow!("into_client_end(/pkg)"))?
        .into_channel();

    let vm_arg = std::ffi::CString::new(vm_name.as_str())?;
    let prov_arg = std::ffi::CString::new(format!("--acp={pid}"))?;
    let mut actions = vec![
        fdio::SpawnAction::set_name(vm_arg.as_c_str()),
        fdio::SpawnAction::add_handle(
            HandleInfo::new(HandleType::FileDescriptor, 0),
            stdin_child.into_handle(),
        ),
        fdio::SpawnAction::add_handle(
            HandleInfo::new(HandleType::FileDescriptor, 1),
            stdout_child.into_handle(),
        ),
        fdio::SpawnAction::add_handle(
            HandleInfo::new(HandleType::User0, 0),
            hyp_res.into_handle(),
        ),
        fdio::SpawnAction::add_handle(
            HandleInfo::new(HandleType::User0, 1),
            vmex_res.into_handle(),
        ),
        fdio::SpawnAction::add_namespace_entry(c"/pkg", pkg_chan.into_handle()),
    ];
    if let Ok(data_dir) = fuchsia_fs::directory::open_in_namespace(
        "/data",
        fio::PERM_READABLE | fio::PERM_WRITABLE,
    ) {
        if let Ok(ce) = data_dir.into_client_end() {
            actions.push(fdio::SpawnAction::add_namespace_entry(
                c"/data",
                ce.into_channel().into_handle(),
            ));
        }
    }

    let process = fdio::spawn_etc(
        &job,
        fdio::SpawnOptions::DEFAULT_LOADER,
        c"/pkg/bin/hirsel-vm-host",
        &[c"hirsel-vm-host", vm_arg.as_c_str(), prov_arg.as_c_str()],
        None,
        &mut actions,
    )
    .map_err(|(s, m)| anyhow!("spawn hirsel-vm-host for {vm_name}: {s}: {m}"))?;

    let koid = process.koid().map(|k| k.raw_koid()).unwrap_or(0);
    let stdin = Arc::new(futures::lock::Mutex::new(fasync::Socket::from_socket(stdin_host)));
    let pending_rpc = Arc::new(Mutex::new(HashMap::<String, oneshot::Sender<Value>>::new()));
    let ready = Arc::new(Mutex::new(false));
    let last_logs = Arc::new(Mutex::new(Vec::<String>::new()));

    let running = Arc::new(RunningProviderVm {
        _job: job,
        process,
        koid,
        stdin: Arc::clone(&stdin),
        pending_rpc: Arc::clone(&pending_rpc),
        ready: Arc::clone(&ready),
        last_logs: Arc::clone(&last_logs),
    });

    {
        let mut st = state.lock().unwrap();
        st.vms.insert(pid.to_string(), Arc::clone(&running));
        if let Some(p) = st.providers.get_mut(pid) {
            p.vm_state = "booting".into();
            p.vm_koid = koid;
            p.vm_note = format!("booting Linux MicroVM ({cli_cmd}) koid={koid}");
            p.active_backend = "microvm_booting".into();
        }
    }

    // Background VM stdout reader: handles LOG, READY, ACP_RX, EGRESS_REQ, TUNNEL_OPEN/TX, ERR.
    let st_bg = Arc::clone(state);
    let pid_s = pid.to_string();
    let vm_name_bg = vm_name.clone();
    let stdin_bg = Arc::clone(&stdin);
    let pending_bg = Arc::clone(&pending_rpc);
    let ready_bg = Arc::clone(&ready);
    let logs_bg = Arc::clone(&last_logs);
    fasync::Task::spawn(async move {
        let mut reader = BufReader::new(fasync::Socket::from_socket(stdout_host));
        type TunnelWrite = Arc<futures::lock::Mutex<futures::io::WriteHalf<fasync::Socket>>>;
        let tunnels: Arc<Mutex<HashMap<u64, TunnelWrite>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let t = line.trim();
                    if let Some(rest) = t.strip_prefix("LOG ") {
                        let msg = String::from_utf8_lossy(&b64_decode(rest)).to_string();
                        if let Ok(mut lg) = logs_bg.lock() {
                            lg.push(msg.clone());
                            if lg.len() > 64 {
                                lg.remove(0);
                            }
                        }
                        if msg.contains("ZX_ERR_NOT_SUPPORTED") || msg.contains("guest_create failed")
                        {
                            let mut st = st_bg.lock().unwrap();
                            if let Some(p) = st.providers.get_mut(&pid_s) {
                                p.vm_note = msg;
                            }
                        }
                    } else if t == "READY" {
                        *ready_bg.lock().unwrap() = true;
                        {
                            let mut st = st_bg.lock().unwrap();
                            if let Some(p) = st.providers.get_mut(&pid_s) {
                                p.vm_state = "ready".into();
                                p.vm_note = format!("Linux MicroVM ready ({vm_name_bg})");
                                p.active_backend = "microvm_acp".into();
                            }
                        }
                        // Start the ACP CLI supervisor inside the MicroVM over /dev/hvc0!
                        let start_cmd = format!("ACP_START {pid_s}\n");
                        let mut w = stdin_bg.lock().await;
                        let _ = w.write_all(start_cmd.as_bytes()).await;
                        let _ = w.flush().await;
                    } else if let Some(rest) = t.strip_prefix("ACP_RX ") {
                        let raw = String::from_utf8_lossy(&b64_decode(rest)).to_string();
                        if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                            if let Some(id_str) = val
                                .get("id")
                                .and_then(|v| v.as_str().map(str::to_string).or_else(|| v.as_u64().map(|n| n.to_string())))
                            {
                                if let Some(tx) = pending_bg.lock().unwrap().remove(&id_str) {
                                    let _ = tx.send(val);
                                    continue;
                                }
                            }
                            let sid = val["params"]["sessionId"]
                                .as_str()
                                .unwrap_or("")
                                .to_string();
                            let mut st = st_bg.lock().unwrap();
                            broadcast_event(&mut st, &sid, &val);
                        }
                    } else if let Some(rest) = t.strip_prefix("EGRESS_REQ ") {
                        let mut parts = rest.splitn(2, ' ');
                        if let (Some(id_s), Some(b64)) = (parts.next(), parts.next()) {
                            if let Ok(req_id) = id_s.parse::<u64>() {
                                let raw_http =
                                    String::from_utf8_lossy(&b64_decode(b64)).to_string();
                                let gw = { st_bg.lock().unwrap().egress.clone() };
                                let stdin_c = Arc::clone(&stdin_bg);
                                let scope = vm_name_bg.clone();
                                fasync::Task::spawn(async move {
                                    let reply_bytes =
                                        relay_vm_http_egress(&gw, &scope, &raw_http).await;
                                    let cmd =
                                        format!("EGRESS_RES {req_id} {}\n", b64_encode(&reply_bytes));
                                    let mut w = stdin_c.lock().await;
                                    let _ = w.write_all(cmd.as_bytes()).await;
                                    let _ = w.flush().await;
                                })
                                .detach();
                            }
                        }
                    } else if let Some(rest) = t.strip_prefix("TUNNEL_OPEN ") {
                        let parts: Vec<&str> = rest.split_whitespace().collect();
                        if parts.len() >= 3 {
                            if let (Ok(tid), Ok(port)) =
                                (parts[0].parse::<u64>(), parts[2].parse::<u16>())
                            {
                                let host = parts[1].to_string();
                                let gw = { st_bg.lock().unwrap().egress.clone() };
                                let scope = vm_name_bg.clone();
                                let stdin_c = Arc::clone(&stdin_bg);
                                let tunnels_c = Arc::clone(&tunnels);
                                fasync::Task::spawn(async move {
                                    let (local, remote) = zx::Socket::create_stream();
                                    match gw.connect_tunnel(&host, port, &scope, remote).await {
                                        Ok((200, _)) => {
                                            let fsock = fasync::Socket::from_socket(local);
                                            let (mut r_half, w_half) = fsock.split();
                                            tunnels_c.lock().unwrap().insert(
                                                tid,
                                                Arc::new(futures::lock::Mutex::new(w_half)),
                                            );
                                            let ok_line = format!("TUNNEL_OK {tid}\n");
                                            {
                                                let mut w = stdin_c.lock().await;
                                                let _ = w.write_all(ok_line.as_bytes()).await;
                                                let _ = w.flush().await;
                                            }
                                            let mut buf = [0u8; 4096];
                                            loop {
                                                match r_half.read(&mut buf).await {
                                                    Ok(0) | Err(_) => break,
                                                    Ok(n) => {
                                                        let rx = format!(
                                                            "TUNNEL_RX {tid} {}\n",
                                                            b64_encode(&buf[..n])
                                                        );
                                                        let mut w = stdin_c.lock().await;
                                                        let _ = w.write_all(rx.as_bytes()).await;
                                                        let _ = w.flush().await;
                                                    }
                                                }
                                            }
                                            tunnels_c.lock().unwrap().remove(&tid);
                                            let close = format!("TUNNEL_CLOSE {tid}\n");
                                            let mut w = stdin_c.lock().await;
                                            let _ = w.write_all(close.as_bytes()).await;
                                        }
                                        Ok((code, err)) => {
                                            let deny = format!(
                                                "TUNNEL_ERR {tid} {code} {}\n",
                                                b64_encode(err.as_bytes())
                                            );
                                            let mut w = stdin_c.lock().await;
                                            let _ = w.write_all(deny.as_bytes()).await;
                                        }
                                        Err(e) => {
                                            let deny = format!(
                                                "TUNNEL_ERR {tid} 502 {}\n",
                                                b64_encode(e.to_string().as_bytes())
                                            );
                                            let mut w = stdin_c.lock().await;
                                            let _ = w.write_all(deny.as_bytes()).await;
                                        }
                                    }
                                })
                                .detach();
                            }
                        }
                    } else if let Some(rest) = t.strip_prefix("TUNNEL_TX ") {
                        let mut parts = rest.splitn(2, ' ');
                        if let (Some(id_s), Some(b64)) = (parts.next(), parts.next()) {
                            if let Ok(tid) = id_s.parse::<u64>() {
                                let data = b64_decode(b64);
                                if let Some(w_half) = tunnels.lock().unwrap().get(&tid).cloned() {
                                    fasync::Task::spawn(async move {
                                        let mut w = w_half.lock().await;
                                        let _ = w.write_all(&data).await;
                                        let _ = w.flush().await;
                                    })
                                    .detach();
                                }
                            }
                        }
                    } else if let Some(rest) = t.strip_prefix("TUNNEL_CLOSE ") {
                        if let Ok(tid) = rest.trim().parse::<u64>() {
                            tunnels.lock().unwrap().remove(&tid);
                        }
                    } else if let Some(rest) = t.strip_prefix("ERR ") {
                        warn!("hirsel_acp: {vm_name_bg} error: {rest}");
                        let mut st = st_bg.lock().unwrap();
                        if let Some(p) = st.providers.get_mut(&pid_s) {
                            p.vm_state = "unavailable".into();
                            p.vm_note = rest.to_string();
                        }
                    }
                }
            }
        }
        // VM process exited
        let mut st = st_bg.lock().unwrap();
        st.vms.remove(&pid_s);
        if let Some(p) = st.providers.get_mut(&pid_s) {
            if p.vm_state != "unavailable" {
                p.vm_state = "stopped".into();
            }
            p.vm_koid = 0;
            p.active_backend =
                if p.sealed_key_live { "egress_direct".into() } else { "unconfigured".into() };
        }
    })
    .detach();

    info!("hirsel_acp: booted provider MicroVM {vm_name} (provider={pid}, koid={koid})");
    Ok(json!({
        "ok": true,
        "provider": pid,
        "vm_name": vm_name,
        "vm_state": "booting",
        "vm_koid": koid,
    }))
}

async fn stop_provider_vm(state: &Arc<Mutex<AcpState>>, provider_id: &str) -> Result<Value> {
    let Some(pid) = canonical_provider_id(provider_id) else {
        return Err(anyhow!("unknown provider '{provider_id}'"));
    };
    let vm = { state.lock().unwrap().vms.remove(pid) };
    if let Some(vm) = vm {
        {
            let mut w = vm.stdin.lock().await;
            let _ = w.write_all(b"STOP\n").await;
            let _ = w.flush().await;
        }
        let _ = vm.process.kill();
    }
    let mut st = state.lock().unwrap();
    if let Some(p) = st.providers.get_mut(pid) {
        p.vm_state = "stopped".into();
        p.vm_koid = 0;
        p.vm_note = "stopped".into();
        p.active_backend =
            if p.sealed_key_live { "egress_direct".into() } else { "unconfigured".into() };
    }
    Ok(json!({ "ok": true, "provider": pid, "vm_state": "stopped" }))
}

async fn relay_vm_http_egress(
    gw: &fegress::GatewayProxy,
    vm_scope: &str,
    raw_http: &str,
) -> Vec<u8> {
    let first_line = raw_http.lines().next().unwrap_or("");
    let mut toks = first_line.split_whitespace();
    let method = toks.next().unwrap_or("GET");
    let raw_target = toks.next().unwrap_or("/");
    let body = raw_http.split("\r\n\r\n").nth(1).unwrap_or("");

    let (host, scheme, port, path) = if let Some(rest) = raw_target.strip_prefix("/openai/") {
        ("api.openai.com".to_string(), "https", 443u16, format!("/{rest}"))
    } else if let Some(rest) = raw_target.strip_prefix("/anthropic/") {
        ("api.anthropic.com".to_string(), "https", 443u16, format!("/{rest}"))
    } else if let Some(rest) = raw_target.strip_prefix("/gemini/") {
        ("generativelanguage.googleapis.com".to_string(), "https", 443u16, format!("/{rest}"))
    } else {
        let h = raw_http
            .lines()
            .skip(1)
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                if k.trim().eq_ignore_ascii_case("host") {
                    Some(v.trim().split(':').next().unwrap_or("").to_string())
                } else {
                    None
                }
            })
            .unwrap_or_else(|| "127.0.0.1".into());
        let use_https = h != "127.0.0.1" && h != "10.0.2.2";
        (h, if use_https { "https" } else { "http" }, if use_https { 443 } else { 7780 }, raw_target.to_string())
    };

    let req_json = json!({
        "host": host,
        "port": port,
        "scheme": scheme,
        "method": method,
        "path": path,
        "body": body,
        "vm_scope": vm_scope,
    })
    .to_string();

    match gw.proxy_(&req_json).await {
        Ok((status, resp_json)) => {
            let parsed = serde_json::from_str::<Value>(&resp_json).unwrap_or_default();
            let http_st = parsed["http_status"].as_u64().unwrap_or(status as u64);
            let b = parsed["body"].as_str().unwrap_or(&resp_json);
            format!(
                "HTTP/1.1 {http_st} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}",
                b.len()
            )
            .into_bytes()
        }
        Err(e) => {
            let msg = format!(r#"{{"error":"{e}"}}"#);
            format!(
                "HTTP/1.1 502 Bad Gateway\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{msg}",
                msg.len()
            )
            .into_bytes()
        }
    }
}

/// Calls a running provider MicroVM via framed ACP JSON-RPC (`ACP_TX` / `ACP_RX`).
async fn vm_acp_call(
    vm: &Arc<RunningProviderVm>,
    rpc_id: String,
    payload: Value,
    timeout_s: u64,
) -> Result<Value> {
    let (tx, rx) = oneshot::channel();
    vm.pending_rpc.lock().unwrap().insert(rpc_id.clone(), tx);
    let line = format!("ACP_TX {}\n", b64_encode(payload.to_string().as_bytes()));
    {
        let mut w = vm.stdin.lock().await;
        w.write_all(line.as_bytes()).await.context("write ACP_TX to MicroVM")?;
        w.flush().await.ok();
    }
    let timer = fasync::Timer::new(Duration::from_secs(timeout_s));
    futures::pin_mut!(timer);
    futures::pin_mut!(rx);
    match futures::future::select(rx, timer).await {
        futures::future::Either::Left((Ok(v), _)) => Ok(v),
        futures::future::Either::Left((Err(_), _)) => Err(anyhow!("provider MicroVM closed ACP channel")),
        futures::future::Either::Right((_, _)) => {
            vm.pending_rpc.lock().unwrap().remove(&rpc_id);
            Err(anyhow!("provider MicroVM ACP request timed out after {timeout_s}s"))
        }
    }
}

/// Direct streaming TLS completion through `egress_gw.cm` (`ProxyStream`) for Anthropic, OpenAI, or Gemini.
async fn direct_egress_complete(
    gw: &fegress::GatewayProxy,
    provider: &str,
    model: &str,
    system: &str,
    prompt: &str,
    max_tokens: u64,
    stream_out: Option<&zx::Socket>,
) -> Result<(String, u64, u64)> {
    let (host, path, req_body) = match provider {
        "claude-code" => {
            let mut body = json!({
                "model": model,
                "max_tokens": max_tokens.clamp(64, 4096),
                "messages": [{ "role": "user", "content": prompt }],
            });
            if !system.is_empty() {
                body["system"] = json!(system);
            }
            ("api.anthropic.com", "/v1/messages".to_string(), body.to_string())
        }
        "codex" => {
            let mut msgs = Vec::new();
            if !system.is_empty() {
                msgs.push(json!({ "role": "system", "content": system }));
            }
            msgs.push(json!({ "role": "user", "content": prompt }));
            let body = json!({
                "model": model,
                "max_tokens": max_tokens.clamp(64, 4096),
                "messages": msgs,
            });
            ("api.openai.com", "/v1/chat/completions".to_string(), body.to_string())
        }
        "antigravity" => {
            let mut body = json!({
                "contents": [{ "role": "user", "parts": [{ "text": prompt }] }],
                "generationConfig": { "maxOutputTokens": max_tokens.clamp(64, 4096) }
            });
            if !system.is_empty() {
                body["systemInstruction"] = json!({ "parts": [{ "text": system }] });
            }
            (
                "generativelanguage.googleapis.com",
                format!("/v1beta/models/{model}:generateContent"),
                body.to_string(),
            )
        }
        _ => return Err(anyhow!("unsupported direct provider '{provider}'")),
    };

    let (local_sock, remote_sock) = zx::Socket::create_stream();
    let req_json = json!({
        "host": host,
        "port": 443,
        "scheme": "https",
        "method": "POST",
        "path": path,
        "body": req_body,
        "vm_scope": "acp",
    })
    .to_string();

    let (status, meta) = gw
        .proxy_stream(&req_json, remote_sock)
        .await
        .context("FIDL egress.ProxyStream")?;

    let mut async_sock = fasync::Socket::from_socket(local_sock);
    let mut raw_bytes = Vec::new();
    let _ = async_sock.read_to_end(&mut raw_bytes).await;
    let body_str = String::from_utf8_lossy(&raw_bytes).to_string();

    if !(200..300).contains(&status) {
        return Err(anyhow!("provider {provider} HTTP {status}: {} ({meta})", &body_str[..body_str.len().min(320)]));
    }

    let parsed: Value = serde_json::from_str(&body_str)
        .with_context(|| format!("parse {provider} response JSON"))?;

    let (text, in_tok, out_tok) = match provider {
        "claude-code" => {
            let text = parsed["content"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|b| b["text"].as_str())
                        .collect::<Vec<_>>()
                        .join("")
                })
                .unwrap_or_default();
            let it = parsed["usage"]["input_tokens"]
                .as_u64()
                .unwrap_or_else(|| estimate_tokens(prompt));
            let ot = parsed["usage"]["output_tokens"]
                .as_u64()
                .unwrap_or_else(|| estimate_tokens(&text));
            (text, it, ot)
        }
        "codex" => {
            let text = parsed["choices"][0]["message"]["content"]
                .as_str()
                .unwrap_or("")
                .to_string();
            let it = parsed["usage"]["prompt_tokens"]
                .as_u64()
                .unwrap_or_else(|| estimate_tokens(prompt));
            let ot = parsed["usage"]["completion_tokens"]
                .as_u64()
                .unwrap_or_else(|| estimate_tokens(&text));
            (text, it, ot)
        }
        "antigravity" => {
            let text = parsed["candidates"][0]["content"]["parts"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|p| p["text"].as_str())
                        .collect::<Vec<_>>()
                        .join("")
                })
                .unwrap_or_default();
            let it = parsed["usageMetadata"]["promptTokenCount"]
                .as_u64()
                .unwrap_or_else(|| estimate_tokens(prompt));
            let ot = parsed["usageMetadata"]["candidatesTokenCount"]
                .as_u64()
                .unwrap_or_else(|| estimate_tokens(&text));
            (text, it, ot)
        }
        _ => (String::new(), 0, 0),
    };

    if let Some(sock) = stream_out {
        for chunk in text.as_bytes().chunks(64) {
            let delta = json!({
                "type": "delta",
                "text": String::from_utf8_lossy(chunk),
                "provider": provider,
                "model": model,
            });
            write_all_zx(sock, format!("{delta}\n").as_bytes());
        }
        let done = json!({
            "type": "done",
            "provider": provider,
            "model": model,
            "input_tokens": in_tok,
            "output_tokens": out_tok,
        });
        write_all_zx(sock, format!("{done}\n").as_bytes());
    }

    Ok((text, in_tok, out_tok))
}

async fn run_tiered_completion(
    state: &Arc<Mutex<AcpState>>,
    req: &Value,
    stream_out: Option<&zx::Socket>,
) -> Value {
    refresh_sealed_keys(state).await;

    let caller = req["caller"].as_str().unwrap_or("os").to_string();
    let tier = req["tier"].as_str().unwrap_or("balanced").to_string();
    let prompt = req["prompt"].as_str().unwrap_or("").to_string();
    let system = req["system"].as_str().unwrap_or("").to_string();
    let max_tokens = req["max_tokens"].as_u64().unwrap_or(1024);
    let provider_override = req["provider"]
        .as_str()
        .and_then(canonical_provider_id)
        .map(str::to_string);
    let model_override = req["model"].as_str().map(str::to_string);

    if prompt.trim().is_empty() {
        return json!({ "ok": false, "error": "empty_prompt" });
    }

    let (candidates, gw, blocked_reason) = {
        let st = state.lock().unwrap();
        if st.killed {
            (vec![], st.egress.clone(), Some("acp_killed_by_f8_revocation"))
        } else if st.sas_locked {
            (vec![], st.egress.clone(), Some("sas_capture_locked"))
        } else {
            let total_spent: u64 = st.providers.values().map(|p| p.usage.cost_micros).sum();
            if total_spent >= st.config.daily_budget_micros {
                (vec![], st.egress.clone(), Some("daily_bank_budget_exhausted"))
            } else {
                let mut list: Vec<(String, String, Option<Arc<RunningProviderVm>>, bool)> =
                    Vec::new();
                if let Some(ref ov) = provider_override {
                    if let Some(p) = st.providers.get(ov) {
                        let m = model_override
                            .clone()
                            .unwrap_or_else(|| p.default_model.clone());
                        let vm = st
                            .vms
                            .get(ov)
                            .filter(|v| *v.ready.lock().unwrap())
                            .cloned();
                        list.push((ov.clone(), m, vm, p.sealed_key_live));
                    }
                } else {
                    let routes = st
                        .config
                        .tiers
                        .get(&tier)
                        .or_else(|| st.config.tiers.get("balanced"))
                        .cloned()
                        .unwrap_or_default();
                    for r in routes {
                        if let Some(p) = st.providers.get(&r.provider) {
                            let vm = st
                                .vms
                                .get(&r.provider)
                                .filter(|v| *v.ready.lock().unwrap())
                                .cloned();
                            let m = model_override.clone().unwrap_or(r.model);
                            list.push((r.provider, m, vm, p.sealed_key_live));
                        }
                    }
                }
                (list, st.egress.clone(), None)
            }
        }
    };

    if let Some(reason) = blocked_reason {
        return json!({ "ok": false, "error": reason, "caller": caller, "tier": tier });
    }

    let t0 = Instant::now();
    let mut errors = Vec::<String>::new();

    for (prov, model, vm_opt, sealed_live) in candidates {
        // 1. Prefer live provider MicroVM ACP zero-tool turn when booted & ready
        if let Some(vm) = vm_opt {
            let rpc_id = {
                let mut st = state.lock().unwrap();
                st.next_rpc_seq += 1;
                format!("tok-{}", st.next_rpc_seq)
            };
            let rpc = json!({
                "jsonrpc": "2.0",
                "id": rpc_id,
                "method": "session/prompt",
                "params": {
                    "ephemeral": true,
                    "tools": [],
                    "mode": "ask",
                    "model": model,
                    "system": system,
                    "prompt": [{ "type": "text", "text": prompt }],
                }
            });
            match vm_acp_call(&vm, rpc_id, rpc, 45).await {
                Ok(resp) => {
                    let text = resp["result"]["text"]
                        .as_str()
                        .or_else(|| resp["result"]["output"].as_str())
                        .unwrap_or("")
                        .to_string();
                    if !text.is_empty() {
                        let elapsed_ms = t0.elapsed().as_millis().max(1) as u64;
                        let in_tok = resp["result"]["usage"]["input_tokens"]
                            .as_u64()
                            .unwrap_or_else(|| estimate_tokens(&prompt));
                        let out_tok = resp["result"]["usage"]["output_tokens"]
                            .as_u64()
                            .unwrap_or_else(|| estimate_tokens(&text));
                        let cost = estimate_cost_micros(&prov, in_tok, out_tok);
                        let tps = (out_tok as f64) / (elapsed_ms as f64 / 1000.0);
                        record_usage(state, &prov, &caller, in_tok, out_tok, cost, tps);
                        if let Some(sock) = stream_out {
                            write_all_zx(
                                sock,
                                format!(
                                    "{}\n",
                                    json!({ "type": "delta", "text": text, "provider": prov, "model": model })
                                )
                                .as_bytes(),
                            );
                            write_all_zx(
                                sock,
                                format!(
                                    "{}\n",
                                    json!({ "type": "done", "provider": prov, "model": model, "input_tokens": in_tok, "output_tokens": out_tok })
                                )
                                .as_bytes(),
                            );
                        }
                        return json!({
                            "ok": true,
                            "text": text,
                            "provider": prov,
                            "model": model,
                            "tier": tier,
                            "caller": caller,
                            "backend": "microvm_acp",
                            "input_tokens": in_tok,
                            "output_tokens": out_tok,
                            "cost_micros": cost,
                            "latency_ms": elapsed_ms,
                            "tok_per_sec": (tps * 10.0).round() / 10.0,
                        });
                    }
                }
                Err(e) => errors.push(format!("{prov}(vm): {e}")),
            }
        }

        // 2. Direct sealed-key TLS 1.3 streaming via isolated egress_gw.cm
        if sealed_live {
            match direct_egress_complete(
                &gw, &prov, &model, &system, &prompt, max_tokens, stream_out,
            )
            .await
            {
                Ok((text, in_tok, out_tok)) => {
                    let elapsed_ms = t0.elapsed().as_millis().max(1) as u64;
                    let cost = estimate_cost_micros(&prov, in_tok, out_tok);
                    let tps = (out_tok as f64) / (elapsed_ms as f64 / 1000.0);
                    record_usage(state, &prov, &caller, in_tok, out_tok, cost, tps);
                    return json!({
                        "ok": true,
                        "text": text,
                        "provider": prov,
                        "model": model,
                        "tier": tier,
                        "caller": caller,
                        "backend": "egress_direct",
                        "input_tokens": in_tok,
                        "output_tokens": out_tok,
                        "cost_micros": cost,
                        "latency_ms": elapsed_ms,
                        "tok_per_sec": (tps * 10.0).round() / 10.0,
                    });
                }
                Err(e) => errors.push(format!("{prov}(egress): {e}")),
            }
        }
    }

    json!({
        "ok": false,
        "error": "no_authenticated_provider",
        "tier": tier,
        "caller": caller,
        "details": errors,
        "hint": "Press F6 (Secure Vault) to seal an Anthropic, OpenAI, or Gemini API key in egress_gw.cm, or run `acp boot codex|claude-code|antigravity` to launch a provider MicroVM."
    })
}

fn record_usage(
    state: &Arc<Mutex<AcpState>>,
    provider: &str,
    caller: &str,
    in_tok: u64,
    out_tok: u64,
    cost_micros: u64,
    tps: f64,
) {
    let mut st = state.lock().unwrap();
    if let Some(p) = st.providers.get_mut(provider) {
        p.usage.requests += 1;
        p.usage.input_tokens += in_tok;
        p.usage.output_tokens += out_tok;
        p.usage.cost_micros += cost_micros;
        p.usage.last_tok_per_sec = (tps * 10.0).round() / 10.0;
    }
    let cu = st.caller_usage.entry(caller.to_string()).or_default();
    cu.requests += 1;
    cu.input_tokens += in_tok;
    cu.output_tokens += out_tok;
    cu.cost_micros += cost_micros;
    cu.last_tok_per_sec = (tps * 10.0).round() / 10.0;
}

async fn handle_acp_rpc(state: &Arc<Mutex<AcpState>>, request_json: &str) -> String {
    let req: Value = match serde_json::from_str(request_json) {
        Ok(v) => v,
        Err(e) => {
            return json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32700, "message": format!("Parse error: {e}") }
            })
            .to_string();
        }
    };
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let method = req["method"].as_str().unwrap_or("");
    let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

    let result: Result<Value, (i64, String)> = match method {
        "initialize" => {
            refresh_sealed_keys(state).await;
            let st = state.lock().unwrap();
            let provs: Vec<&String> = st.providers.keys().collect();
            Ok(json!({
                "protocolVersion": 1,
                "agentInfo": {
                    "name": "hirsel-os-acp",
                    "title": "Hirsel-OS Native ACP Bus",
                    "version": "0.2.0"
                },
                "agentCapabilities": {
                    "loadSession": true,
                    "promptCapabilities": { "embeddedContext": true, "image": false },
                    "mcpCapabilities": { "http": true, "sse": true },
                    "hirselOs": {
                        "providers": provs,
                        "tokenBroker": true,
                        "microvmIsolation": st.hypervisor_supported,
                        "approvalMode": st.config.approval_mode,
                        "mcpEndpoint": "/_hirsel/mcp"
                    }
                },
                "authMethods": [
                    { "id": "sas-vault", "name": "F6 SAS Sealed Key (egress_gw.cm)" },
                    { "id": "microvm-oauth", "name": "Provider MicroVM OAuth (allowlisted CONNECT)" }
                ]
            }))
        }
        "authenticate" => {
            refresh_sealed_keys(state).await;
            let st = state.lock().unwrap();
            let list: Vec<Value> = st
                .providers
                .values()
                .map(|p| {
                    json!({
                        "provider": p.id,
                        "sealed_key_live": p.sealed_key_live,
                        "vm_state": p.vm_state,
                        "active_backend": p.active_backend,
                    })
                })
                .collect();
            Ok(json!({ "authenticated": list.iter().any(|x| x["active_backend"] != "unconfigured"), "providers": list }))
        }
        "providers/list" => {
            refresh_sealed_keys(state).await;
            let st = state.lock().unwrap();
            let mut list: Vec<ProviderInfo> = st.providers.values().cloned().collect();
            list.sort_by(|a, b| a.id.cmp(&b.id));
            Ok(json!({
                "providers": list,
                "tiers": st.config.tiers,
                "approval_mode": st.config.approval_mode,
                "auto_tier_tokens": st.config.auto_tier_tokens,
                "hypervisor_supported": st.hypervisor_supported,
                "hypervisor_note": st.hypervisor_note,
                "sas_locked": st.sas_locked,
                "killed": st.killed,
            }))
        }
        "session/new" => {
            let prov_req = params["provider"].as_str().unwrap_or("claude-code");
            let prov = canonical_provider_id(prov_req).unwrap_or("claude-code").to_string();
            let mut st = state.lock().unwrap();
            st.next_session_seq += 1;
            let sid = format!("acp-{}-{}", prov, st.next_session_seq);
            let default_model = st
                .providers
                .get(&prov)
                .map(|p| p.default_model.clone())
                .unwrap_or_else(|| "claude-sonnet-4-5".into());
            let model = params["model"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or(default_model);
            let mode = params["mode"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| st.config.approval_mode.clone());
            let cwd = params["cwd"].as_str().unwrap_or("/data").to_string();
            let now_ms = st.boot_instant.elapsed().as_millis() as u64;
            let sess = AcpSession {
                id: sid.clone(),
                provider: prov.clone(),
                model: model.clone(),
                mode: mode.clone(),
                cwd,
                created_ms: now_ms,
                active_turn: false,
                messages: Vec::new(),
            };
            st.sessions.insert(sid.clone(), sess);
            save_sessions(&st.sessions);
            let avail_models = st
                .providers
                .get(&prov)
                .map(|p| p.models.clone())
                .unwrap_or_default();
            Ok(json!({
                "sessionId": sid,
                "provider": prov,
                "models": { "currentModelId": model, "availableModels": avail_models },
                "modes": { "currentModeId": mode, "availableModes": ["read-only", "supervised", "auto-apps"] }
            }))
        }
        "session/load" => {
            let sid = params["sessionId"].as_str().unwrap_or("");
            let st = state.lock().unwrap();
            if let Some(s) = st.sessions.get(sid) {
                Ok(json!({ "session": s }))
            } else {
                Err((-32004, format!("session '{sid}' not found")))
            }
        }
        "session/set_mode" => {
            let sid = params["sessionId"].as_str().unwrap_or("");
            let mode = params["modeId"].as_str().unwrap_or("supervised").to_string();
            let mut st = state.lock().unwrap();
            if let Some(s) = st.sessions.get_mut(sid) {
                s.mode = mode.clone();
                save_sessions(&st.sessions);
                Ok(json!({ "sessionId": sid, "modeId": mode }))
            } else {
                Err((-32004, format!("session '{sid}' not found")))
            }
        }
        "session/set_model" => {
            let sid = params["sessionId"].as_str().unwrap_or("");
            let model = params["modelId"].as_str().unwrap_or("").to_string();
            let mut st = state.lock().unwrap();
            if let Some(s) = st.sessions.get_mut(sid) {
                s.model = model.clone();
                save_sessions(&st.sessions);
                Ok(json!({ "sessionId": sid, "modelId": model }))
            } else {
                Err((-32004, format!("session '{sid}' not found")))
            }
        }
        "session/cancel" => {
            let sid = params["sessionId"].as_str().unwrap_or("");
            let vm_to_cancel = {
                let mut st = state.lock().unwrap();
                if let Some(s) = st.sessions.get_mut(sid) {
                    s.active_turn = false;
                    let prov = s.provider.clone();
                    broadcast_event(
                        &mut st,
                        sid,
                        &json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": { "sessionId": sid, "update": { "sessionUpdate": "turn_cancelled" } }
                        }),
                    );
                    st.vms.get(&prov).cloned()
                } else {
                    None
                }
            };
            if let Some(vm) = vm_to_cancel {
                let cancel_msg = json!({
                    "jsonrpc": "2.0",
                    "method": "session/cancel",
                    "params": { "sessionId": sid }
                });
                let line = format!("ACP_TX {}\n", b64_encode(cancel_msg.to_string().as_bytes()));
                let mut w = vm.stdin.lock().await;
                let _ = w.write_all(line.as_bytes()).await;
            }
            Ok(json!({ "cancelled": true, "sessionId": sid }))
        }
        "session/prompt" => {
            let sid = params["sessionId"].as_str().unwrap_or("").to_string();
            let prompt_text = if let Some(arr) = params["prompt"].as_array() {
                arr.iter()
                    .filter_map(|p| p["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                params["prompt"].as_str().unwrap_or("").to_string()
            };
            let (prov, model) = {
                let mut st = state.lock().unwrap();
                let ts = st.boot_instant.elapsed().as_millis() as u64;
                if let Some(s) = st.sessions.get_mut(&sid) {
                    s.active_turn = true;
                    s.messages.push(AcpMessage {
                        role: "user".into(),
                        text: prompt_text.clone(),
                        ts_ms: ts,
                    });
                    (s.provider.clone(), s.model.clone())
                } else {
                    (
                        canonical_provider_id(params["provider"].as_str().unwrap_or("claude-code"))
                            .unwrap_or("claude-code")
                            .to_string(),
                        params["model"].as_str().unwrap_or("").to_string(),
                    )
                }
            };

            let comp_req = json!({
                "caller": format!("acp:{sid}"),
                "provider": prov,
                "model": if model.is_empty() { Value::Null } else { json!(model) },
                "prompt": prompt_text,
                "system": params["system"].as_str().unwrap_or("You are a native Hirsel-OS ACP agent."),
            });
            let res = run_tiered_completion(state, &comp_req, None).await;
            let mut st = state.lock().unwrap();
            if res["ok"].as_bool() == Some(true) {
                let reply = res["text"].as_str().unwrap_or("").to_string();
                let ts = st.boot_instant.elapsed().as_millis() as u64;
                if let Some(s) = st.sessions.get_mut(&sid) {
                    s.active_turn = false;
                    s.messages.push(AcpMessage {
                        role: "assistant".into(),
                        text: reply.clone(),
                        ts_ms: ts,
                    });
                }
                save_sessions(&st.sessions);
                broadcast_event(
                    &mut st,
                    &sid,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "sessionId": sid,
                            "update": {
                                "sessionUpdate": "agent_message_chunk",
                                "content": { "type": "text", "text": reply }
                            }
                        }
                    }),
                );
                Ok(json!({
                    "stopReason": "end_turn",
                    "sessionId": sid,
                    "provider": res["provider"],
                    "model": res["model"],
                    "backend": res["backend"],
                    "text": reply,
                    "usage": {
                        "inputTokens": res["input_tokens"],
                        "outputTokens": res["output_tokens"],
                        "costMicros": res["cost_micros"],
                    }
                }))
            } else {
                if let Some(s) = st.sessions.get_mut(&sid) {
                    s.active_turn = false;
                }
                Err((
                    -32010,
                    format!(
                        "{}: {}",
                        res["error"].as_str().unwrap_or("provider_error"),
                        res["hint"].as_str().unwrap_or("")
                    ),
                ))
            }
        }
        other => Err((-32601, format!("ACP method '{other}' not found"))),
    };

    match result {
        Ok(v) => json!({ "jsonrpc": "2.0", "id": id, "result": v }).to_string(),
        Err((code, message)) => {
            json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
                .to_string()
        }
    }
}

async fn handle_control(state: &Arc<Mutex<AcpState>>, op: &str, arg: &str) -> String {
    match op {
        "sas_lock" => {
            state.lock().unwrap().sas_locked = true;
            json!({ "ok": true, "sas_locked": true }).to_string()
        }
        "sas_unlock" => {
            state.lock().unwrap().sas_locked = false;
            json!({ "ok": true, "sas_locked": false }).to_string()
        }
        "kill_all" => {
            let vms_to_kill: Vec<Arc<RunningProviderVm>> = {
                let mut st = state.lock().unwrap();
                st.killed = true;
                for s in st.sessions.values_mut() {
                    s.active_turn = false;
                }
                st.vms.drain().map(|(_, v)| v).collect()
            };
            for vm in vms_to_kill {
                let _ = vm.process.kill();
            }
            {
                let mut st = state.lock().unwrap();
                for p in st.providers.values_mut() {
                    p.vm_state = "stopped".into();
                    p.vm_koid = 0;
                }
            }
            json!({ "ok": true, "killed": true }).to_string()
        }
        "restore" => {
            state.lock().unwrap().killed = false;
            json!({ "ok": true, "killed": false }).to_string()
        }
        "vm_boot" => match boot_provider_vm(state, arg).await {
            Ok(v) => v.to_string(),
            Err(e) => json!({ "ok": false, "error": format!("{e:#}") }).to_string(),
        },
        "vm_stop" => match stop_provider_vm(state, arg).await {
            Ok(v) => v.to_string(),
            Err(e) => json!({ "ok": false, "error": format!("{e:#}") }).to_string(),
        },
        "set_approval_mode" => {
            let mode = match arg.trim() {
                "read-only" | "supervised" | "auto-apps" => arg.trim().to_string(),
                _ => return json!({ "ok": false, "error": "invalid_approval_mode" }).to_string(),
            };
            let mut st = state.lock().unwrap();
            st.config.approval_mode = mode.clone();
            save_config(&st.config);
            json!({ "ok": true, "approval_mode": mode }).to_string()
        }
        "set_config" => {
            if let Ok(v) = serde_json::from_str::<Value>(arg) {
                let mut st = state.lock().unwrap();
                if let Some(m) = v["approval_mode"].as_str() {
                    if matches!(m, "read-only" | "supervised" | "auto-apps") {
                        st.config.approval_mode = m.to_string();
                    }
                }
                if let Some(b) = v["auto_tier_tokens"].as_bool() {
                    st.config.auto_tier_tokens = b;
                }
                if let Some(lim) = v["daily_budget_micros"].as_u64() {
                    st.config.daily_budget_micros = lim;
                }
                if let Some(tiers_obj) = v["tiers"].as_object() {
                    for (tname, arr) in tiers_obj {
                        if let Ok(routes) = serde_json::from_value::<Vec<TierRoute>>(arr.clone()) {
                            st.config.tiers.insert(tname.clone(), routes);
                        }
                    }
                }
                save_config(&st.config);
                json!({ "ok": true, "config": st.config }).to_string()
            } else {
                json!({ "ok": false, "error": "invalid_json" }).to_string()
            }
        }
        "get_sessions" => {
            let st = state.lock().unwrap();
            let mut list: Vec<&AcpSession> = st.sessions.values().collect();
            list.sort_by_key(|s| s.created_ms);
            json!({ "sessions": list }).to_string()
        }
        "vm_logs" => {
            let pid = canonical_provider_id(arg).unwrap_or("claude-code");
            let st = state.lock().unwrap();
            let logs = st
                .vms
                .get(pid)
                .map(|vm| vm.last_logs.lock().unwrap().clone())
                .unwrap_or_default();
            json!({ "provider": pid, "logs": logs }).to_string()
        }
        _ => json!({ "ok": false, "error": format!("unknown control op '{op}'") }).to_string(),
    }
}

async fn handle_bus_stream(mut stream: BusRequestStream, state: Arc<Mutex<AcpState>>) {
    while let Ok(Some(req)) = stream.try_next().await {
        match req {
            BusRequest::ListProviders { responder } => {
                refresh_sealed_keys(&state).await;
                let payload = {
                    let st = state.lock().unwrap();
                    let mut list: Vec<ProviderInfo> = st.providers.values().cloned().collect();
                    list.sort_by(|a, b| a.id.cmp(&b.id));
                    json!({
                        "component": "hirsel_acp.cm",
                        "arch": std::env::consts::ARCH,
                        "providers": list,
                        "tiers": st.config.tiers,
                        "approval_mode": st.config.approval_mode,
                        "auto_tier_tokens": st.config.auto_tier_tokens,
                        "hypervisor_supported": st.hypervisor_supported,
                        "hypervisor_note": st.hypervisor_note,
                        "sas_locked": st.sas_locked,
                        "killed": st.killed,
                        "session_count": st.sessions.len(),
                    })
                    .to_string()
                };
                let _ = responder.send(&payload);
            }
            BusRequest::Rpc { request_json, responder } => {
                let resp = handle_acp_rpc(&state, &request_json).await;
                let _ = responder.send(&resp);
            }
            BusRequest::OpenStream { session_id, events, responder } => {
                state.lock().unwrap().subscribers.push(StreamSub {
                    session_filter: session_id,
                    socket: events,
                });
                let _ = responder.send(true, "");
            }
            BusRequest::Control { op, arg, responder } => {
                let resp = handle_control(&state, &op, &arg).await;
                let _ = responder.send(&resp);
            }
        }
    }
}

async fn handle_token_broker_stream(
    mut stream: TokenBrokerRequestStream,
    state: Arc<Mutex<AcpState>>,
) {
    while let Ok(Some(req)) = stream.try_next().await {
        match req {
            TokenBrokerRequest::Complete { request_json, responder } => {
                let parsed = serde_json::from_str::<Value>(&request_json).unwrap_or_default();
                let resp = run_tiered_completion(&state, &parsed, None).await;
                let _ = responder.send(&resp.to_string());
            }
            TokenBrokerRequest::CompleteStream { request_json, out, responder } => {
                let parsed = serde_json::from_str::<Value>(&request_json).unwrap_or_default();
                let resp = run_tiered_completion(&state, &parsed, Some(&out)).await;
                let ok = resp["ok"].as_bool().unwrap_or(false);
                let _ = responder.send(ok, &resp.to_string());
            }
            TokenBrokerRequest::Usage { responder } => {
                let payload = {
                    let st = state.lock().unwrap();
                    let total_in: u64 = st.providers.values().map(|p| p.usage.input_tokens).sum();
                    let total_out: u64 = st.providers.values().map(|p| p.usage.output_tokens).sum();
                    let total_cost: u64 = st.providers.values().map(|p| p.usage.cost_micros).sum();
                    let total_reqs: u64 = st.providers.values().map(|p| p.usage.requests).sum();
                    let by_provider: HashMap<&str, &ProviderUsage> = st
                        .providers
                        .iter()
                        .map(|(k, v)| (k.as_str(), &v.usage))
                        .collect();
                    json!({
                        "total_requests": total_reqs,
                        "total_input_tokens": total_in,
                        "total_output_tokens": total_out,
                        "total_cost_micros": total_cost,
                        "daily_budget_micros": st.config.daily_budget_micros,
                        "by_provider": by_provider,
                        "by_caller": st.caller_usage,
                        "sas_locked": st.sas_locked,
                        "killed": st.killed,
                    })
                    .to_string()
                };
                let _ = responder.send(&payload);
            }
        }
    }
}

enum IncomingService {
    Bus(BusRequestStream),
    TokenBroker(TokenBrokerRequestStream),
}

#[fuchsia::main(logging = true)]
async fn main() -> Result<()> {
    let egress = connect_to_protocol::<fegress::GatewayMarker>()
        .context("connect private FIDL fuchsia.hirsel.egress.Gateway")?;

    let (hypervisor_supported, hypervisor_note) =
        if !std::path::Path::new("/pkg/bin/hirsel-vm-host").exists() {
            (false, "hirsel-vm-host not bundled".to_string())
        } else {
            match connect_to_protocol::<fkernel::HypervisorResourceMarker>() {
                Ok(p) => match p.get().await {
                    Ok(_) => (
                        true,
                        format!("HypervisorResource ready ({}; per-provider MicroVMs enabled)", std::env::consts::ARCH),
                    ),
                    Err(e) => (false, format!("HypervisorResource unavailable ({e})")),
                },
                Err(e) => (false, format!("HypervisorResource not routed ({e})")),
            }
        };

    let config = load_config();
    let sessions = load_sessions();
    let providers = default_providers();

    info!(
        "hirsel_acp.cm starting (arch={}, hypervisor={}, providers=codex,antigravity,claude-code)",
        std::env::consts::ARCH,
        hypervisor_supported
    );

    let state = Arc::new(Mutex::new(AcpState {
        config,
        providers,
        vms: HashMap::new(),
        sessions,
        caller_usage: HashMap::new(),
        subscribers: Vec::new(),
        sas_locked: false,
        killed: false,
        next_session_seq: 1,
        next_rpc_seq: 1,
        boot_instant: Instant::now(),
        hypervisor_supported,
        hypervisor_note,
        egress,
    }));

    refresh_sealed_keys(&state).await;

    let mut fs = ServiceFs::new_local();
    fs.dir("svc")
        .add_fidl_service(IncomingService::Bus)
        .add_fidl_service(IncomingService::TokenBroker);
    fs.take_and_serve_directory_handle().context("serve outgoing hirsel_acp FIDL dir")?;

    fs.for_each_concurrent(None, |service| {
        let st = Arc::clone(&state);
        async move {
            match service {
                IncomingService::Bus(stream) => handle_bus_stream(stream, st).await,
                IncomingService::TokenBroker(stream) => handle_token_broker_stream(stream, st).await,
            }
        }
    })
    .await;
    Ok(())
}
