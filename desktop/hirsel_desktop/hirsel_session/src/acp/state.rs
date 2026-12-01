use fidl_fuchsia_hirsel_egress as fegress;
use fuchsia_async as fasync;
use futures::channel::oneshot;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub const ACP_CONFIG_PATH: &str = "/data/acp_config.json";
pub const ACP_SESSIONS_PATH: &str = "/data/acp_sessions.json";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TierRoute {
    pub provider: String,
    pub model: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AcpConfig {
    pub approval_mode: String, // "read-only" | "supervised" | "auto-apps"
    pub auto_tier_tokens: bool,
    pub daily_budget_micros: u64,
    pub tiers: HashMap<String, Vec<TierRoute>>,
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
pub struct AcpMessage {
    pub role: String,
    pub text: String,
    pub ts_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AcpSession {
    pub id: String,
    pub provider: String,
    pub model: String,
    pub mode: String,
    pub cwd: String,
    pub created_ms: u64,
    pub active_turn: bool,
    pub messages: Vec<AcpMessage>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ProviderUsage {
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_micros: u64,
    pub last_tok_per_sec: f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct ProviderInfo {
    pub id: String,
    pub display_name: String,
    pub vendor: String,
    pub vm_name: String,
    pub cli_command: String,
    pub egress_host: String,
    pub models: Vec<String>,
    pub default_model: String,
    pub vm_state: String,
    pub vm_koid: u64,
    pub vm_note: String,
    pub sealed_key_live: bool,
    pub active_backend: String,
    pub usage: ProviderUsage,
}

pub struct RunningProviderVm {
    pub _job: zx::Job,
    pub process: zx::Process,
    pub koid: u64,
    pub stdin: Arc<futures::lock::Mutex<fasync::Socket>>,
    pub pending_rpc: Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>,
    pub ready: Arc<Mutex<bool>>,
    pub last_logs: Arc<Mutex<Vec<String>>>,
}

pub struct StreamSub {
    pub session_filter: String,
    pub socket: zx::Socket,
}

pub struct AcpState {
    pub config: AcpConfig,
    pub providers: HashMap<String, ProviderInfo>,
    pub vms: HashMap<String, Arc<RunningProviderVm>>,
    pub sessions: HashMap<String, AcpSession>,
    pub caller_usage: HashMap<String, ProviderUsage>,
    pub subscribers: Vec<StreamSub>,
    pub sas_locked: bool,
    pub killed: bool,
    pub next_session_seq: u64,
    pub next_rpc_seq: u64,
    pub boot_instant: Instant,
    pub hypervisor_supported: bool,
    pub hypervisor_note: String,
    pub egress: fegress::GatewayProxy,
}

pub fn b64_encode(input: &[u8]) -> String {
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

pub fn b64_decode(s: &str) -> Vec<u8> {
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

pub fn load_config() -> AcpConfig {
    std::fs::read_to_string(ACP_CONFIG_PATH)
        .ok()
        .and_then(|raw| serde_json::from_str::<AcpConfig>(&raw).ok())
        .unwrap_or_default()
}

pub fn save_config(cfg: &AcpConfig) {
    if let Ok(json) = serde_json::to_string_pretty(cfg) {
        let _ = std::fs::write(ACP_CONFIG_PATH, json);
    }
}

pub fn load_sessions() -> HashMap<String, AcpSession> {
    std::fs::read_to_string(ACP_SESSIONS_PATH)
        .ok()
        .and_then(|raw| serde_json::from_str::<HashMap<String, AcpSession>>(&raw).ok())
        .unwrap_or_default()
}

pub fn save_sessions(sessions: &HashMap<String, AcpSession>) {
    if let Ok(json) = serde_json::to_string_pretty(sessions) {
        let _ = std::fs::write(ACP_SESSIONS_PATH, json);
    }
}

pub fn default_providers() -> HashMap<String, ProviderInfo> {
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

pub fn canonical_provider_id(name: &str) -> Option<&'static str> {
    match name.trim().to_ascii_lowercase().as_str() {
        "codex" | "openai" | "vm-codex" => Some("codex"),
        "antigravity" | "gemini" | "google" | "vm-antigravity" => Some("antigravity"),
        "claude" | "claude-code" | "anthropic" | "vm-claude" => Some("claude-code"),
        _ => None,
    }
}

pub fn estimate_tokens(text: &str) -> u64 {
    ((text.len() as u64).saturating_add(3)) / 4
}

pub fn estimate_cost_micros(provider: &str, in_tok: u64, out_tok: u64) -> u64 {
    let (in_per_m, out_per_m) = match provider {
        "claude-code" => (3_000_000u64, 15_000_000u64),
        "codex" => (2_500_000u64, 10_000_000u64),
        "antigravity" => (1_250_000u64, 5_000_000u64),
        _ => (2_000_000u64, 8_000_000u64),
    };
    (in_tok.saturating_mul(in_per_m) + out_tok.saturating_mul(out_per_m)) / 1_000_000
}

pub fn broadcast_event(state: &mut AcpState, session_id: &str, payload: &Value) {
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

pub async fn refresh_sealed_keys(state: &Arc<Mutex<AcpState>>) {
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

