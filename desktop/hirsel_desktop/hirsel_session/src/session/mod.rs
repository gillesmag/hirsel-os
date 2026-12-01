mod events;
mod http;
mod http_routes;
mod init;
mod input;
mod live_ops;
mod mcp;
mod scene;
mod shell_exec;
mod units;
mod web_views;

use crate::activity::{ActivityMonitor, ActivitySnapshot};
use crate::apps::AppRegistry;
use crate::assets_client::AssetsClient;
use crate::eval_client::EvalClient;
use crate::flatland_ui;
use crate::instances;
use crate::js_client::JsSandboxClient;
use crate::painter;
use crate::places_client::{BoardSnapshot, PlacesClient, ScenePlan};
use crate::repl::HirselReplState;
use crate::shell::{ShellExecResponse, ShellState};
use crate::sshd;
use crate::vm_client::{VmClient, VmEvent, VmExecResult};
use crate::vt100;
use crate::wm_input;
use anyhow::{Context, Result};
use fidl_fuchsia_hirsel_acp as facp;
use fidl_fuchsia_hirsel_egress as fegress;
use fidl_fuchsia_ui_composition as fland;
use fidl_fuchsia_ui_views as fviews;
use fidl_fuchsia_web as fweb;
use fuchsia_component::client::connect_to_protocol;
use futures::StreamExt;
use futures::channel::mpsc::{UnboundedSender, unbounded};
use futures::channel::oneshot;
use log::{error, info};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

const TOP_BAR_H: u32 = 44;
const WEB_BAR_H: u32 = 28;
const BORDER_PX: i32 = 2;
const STATE_PATH: &str = "/data/hirsel_state.json";
const INK_PATH: &str = "/data/ink.json";
const SETTINGS_PATH: &str = "/data/settings.json";
const SAS_HOSTS: &[&str] = &[
    "api.anthropic.com",
    "api.openai.com",
    "generativelanguage.googleapis.com",
    "api.github.com",
    "example.com",
];

fn default_ui_scale_pct() -> u32 {
    125
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WorkstationSettings {
    wifi_enabled: bool,
    wifi_ssid: String,
    wifi_security: String,
    wifi_saved: Vec<String>,
    wifi_passphrase_len: usize,
    net_mode: String,
    dns_primary: String,
    dns_secondary: String,
    #[serde(default = "default_ui_scale_pct")]
    ui_scale_pct: u32,
    #[serde(skip)]
    phys_w: u32,
    #[serde(skip)]
    phys_h: u32,
    #[serde(skip)]
    settings_open_seq: u64,
}

impl Default for WorkstationSettings {
    fn default() -> Self {
        Self {
            wifi_enabled: true,
            wifi_ssid: String::new(),
            wifi_security: "WPA3-SAE".to_string(),
            wifi_saved: Vec::new(),
            wifi_passphrase_len: 0,
            net_mode: "dhcp".to_string(),
            dns_primary: "1.1.1.1".to_string(),
            dns_secondary: "9.9.9.9".to_string(),
            ui_scale_pct: default_ui_scale_pct(),
            phys_w: 1600,
            phys_h: 1000,
            settings_open_seq: 0,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HttpRole {
    HostControl,
    Figments,
    UntrustedWeb,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct PersistedState {
    room: String,
    #[serde(default)]
    theme: String,
    audit_log: Vec<String>,
}

struct IdGen(u64);
impl IdGen {
    fn new() -> Self { Self(1) }
    fn next_transform_id(&mut self) -> fland::TransformId {
        let id = self.0;
        self.0 += 1;
        fland::TransformId { value: id }
    }
    fn next_content_id(&mut self) -> fland::ContentId {
        let id = self.0;
        self.0 += 1;
        fland::ContentId { value: id }
    }
}

fn new_view_creation_token_pair() -> (fviews::ViewCreationToken, fviews::ViewportCreationToken) {
    let (v, vp) = zx::Channel::create();
    (fviews::ViewCreationToken { value: v }, fviews::ViewportCreationToken { value: vp })
}

fn new_view_identity() -> Result<(fviews::ViewIdentityOnCreation, fviews::ViewRef, fviews::ViewRef)> {
    let (control_ep, view_ep) = zx::EventPair::create();
    let ctrl_rights = (zx::Rights::BASIC | zx::Rights::SIGNAL | zx::Rights::SIGNAL_PEER) - zx::Rights::DUPLICATE;
    let control_ep = control_ep.replace_handle(ctrl_rights)?;
    let view_ep = view_ep.replace_handle(zx::Rights::BASIC)?;
    let vr1 = fviews::ViewRef { reference: view_ep.duplicate_handle(zx::Rights::SAME_RIGHTS)? };
    let vr2 = fviews::ViewRef { reference: view_ep.duplicate_handle(zx::Rights::SAME_RIGHTS)? };
    let ident = fviews::ViewIdentityOnCreation {
        view_ref: fviews::ViewRef { reference: view_ep },
        view_ref_control: fviews::ViewRefControl { reference: control_ep },
    };
    Ok((ident, vr1, vr2))
}

#[derive(Clone, Debug)]
pub(crate) struct StagedHttpEffect {
    host: String,
    port: u16,
    scheme: String,
    path: String,
    method: String,
}

pub(crate) enum ShellMsg {
    WmCommand {
        cmd: String,
        reply: Option<oneshot::Sender<Result<ScenePlan>>>,
    },
    GetState {
        reply: oneshot::Sender<ScenePlan>,
    },
    GetAudit {
        reply: oneshot::Sender<Vec<String>>,
    },
    GetBoard {
        reply: oneshot::Sender<BoardSnapshot>,
    },
    BoardOp {
        payload: serde_json::Value,
        reply: oneshot::Sender<Result<BoardSnapshot>>,
    },
    GetInk {
        reply: oneshot::Sender<Vec<serde_json::Value>>,
    },
    AddInk {
        stroke: serde_json::Value,
        reply: oneshot::Sender<Vec<serde_json::Value>>,
    },
    GetTheme {
        reply: oneshot::Sender<String>,
    },
    SetTheme {
        theme: String,
        reply: oneshot::Sender<String>,
    },
    GetSettings {
        reply: oneshot::Sender<WorkstationSettings>,
    },
    UpdateSettings {
        payload: serde_json::Value,
        reply: oneshot::Sender<WorkstationSettings>,
    },
    ToggleSettingsUi,
    PowerAction {
        action: &'static str,
    },
    ListVms {
        reply: oneshot::Sender<serde_json::Value>,
    },
    SpawnNamedVm {
        name: String,
        reply: oneshot::Sender<Result<serde_json::Value>>,
    },
    ExecNamedVm {
        name: String,
        cmd: String,
        reply: oneshot::Sender<Result<VmExecResult>>,
    },
    AgentRun {
        goal: String,
        reply: oneshot::Sender<Result<serde_json::Value>>,
    },
    WebNavigate {
        url: String,
        reply: oneshot::Sender<Result<serde_json::Value>>,
    },
    SetClientDiag {
        info: serde_json::Value,
    },
    GetClientDiag {
        reply: oneshot::Sender<serde_json::Value>,
    },
    VmStatus {
        reply: oneshot::Sender<bool>,
    },
    DevExec {
        cmd: String,
        reply: Option<oneshot::Sender<Result<VmExecResult>>>,
    },
    VmIncoming(VmEvent),
    JsEval {
        code: String,
        reply: oneshot::Sender<Result<serde_json::Value>>,
    },
    ClipSet {
        domain: String,
        text: String,
        reply: oneshot::Sender<Result<ScenePlan>>,
    },
    PowerboxPaste {
        from: String,
        to: String,
        reply: oneshot::Sender<Result<serde_json::Value>>,
    },
    StageEffect {
        effect: StagedHttpEffect,
        cost_micros: u64,
        summary: String,
        reply: Option<oneshot::Sender<Result<ScenePlan>>>,
    },
    ApprovePending {
        reply: Option<oneshot::Sender<Result<serde_json::Value>>>,
    },
    MouseClick {
        x: f32,
        y: f32,
    },
    MouseMove {
        x: f32,
        y: f32,
    },
    MouseUp {
        x: f32,
        y: f32,
    },
    MouseExit,
    BrowserViewRef {
        surface_id: String,
        view_ref: fviews::ViewRef,
    },
    DevKeyChar(char),
    DevKeyBackspace,
    DevKeyEnter,
    KeyUp,
    KeyDown,
    SasCycleHost,
    GetActivity {
        reply: oneshot::Sender<ActivitySnapshot>,
    },
    ActivityTick,
    ActivityRestart {
        name: String,
        reply: Option<oneshot::Sender<Result<serde_json::Value>>>,
    },
    ShellGet {
        reply: oneshot::Sender<serde_json::Value>,
    },
    ShellExec {
        cmd: String,
        cols: Option<usize>,
        reply: Option<oneshot::Sender<ShellExecResponse>>,
    },
    GetOsTree {
        reply: oneshot::Sender<serde_json::Value>,
    },
    HirselEval {
        source: String,
        check_only: bool,
        reply: oneshot::Sender<serde_json::Value>,
    },
    AppsList {
        reply: oneshot::Sender<serde_json::Value>,
    },
    AppGet {
        name: String,
        reply: oneshot::Sender<Option<serde_json::Value>>,
    },
    AppUpdate {
        name: String,
        source: String,
        note: String,
        reply: oneshot::Sender<serde_json::Value>,
    },
    AppRollback {
        name: String,
        reply: oneshot::Sender<serde_json::Value>,
    },
    AppRun {
        name: String,
        reply: oneshot::Sender<serde_json::Value>,
    },
    McpRpc {
        request_json: String,
        reply: oneshot::Sender<serde_json::Value>,
    },
    ReplGet {
        reply: oneshot::Sender<serde_json::Value>,
    },
    ReplEval {
        line: String,
        reply: oneshot::Sender<serde_json::Value>,
    },
    UnitsList {
        reply: oneshot::Sender<serde_json::Value>,
    },
    UnitCompile {
        name: String,
        source: String,
        reply: oneshot::Sender<serde_json::Value>,
    },
    UnitRun {
        name: String,
        args: Vec<String>,
        reply: oneshot::Sender<serde_json::Value>,
    },
    UnitDrop {
        name: String,
        reply: oneshot::Sender<serde_json::Value>,
    },
    InstancesList {
        reply: oneshot::Sender<serde_json::Value>,
    },
    InstanceSpawn {
        unit: String,
        args: String,
        target: String,
        reply: oneshot::Sender<serde_json::Value>,
    },
    InstanceEvent {
        id: String,
        event: String,
        field: String,
        value: String,
        reply: oneshot::Sender<serde_json::Value>,
    },
    InstanceMove {
        id: String,
        target: String,
        reply: oneshot::Sender<serde_json::Value>,
    },
    InstanceClose {
        id: String,
        reply: oneshot::Sender<serde_json::Value>,
    },
    Which {
        name: String,
        reply: oneshot::Sender<serde_json::Value>,
    },
    GetDevices {
        mode: String,
        reply: oneshot::Sender<serde_json::Value>,
    },
    SshStatus {
        reply: oneshot::Sender<serde_json::Value>,
    },
    SshAddKey {
        key: String,
        reply: oneshot::Sender<serde_json::Value>,
    },
    AuditEvent {
        entry: String,
    },
    SetFigmentsUiTree {
        tree: serde_json::Value,
    },
    ChildViewRef {
        domain: &'static str,
        view_ref: fviews::ViewRef,
    },
    NextFrameBegin(u32),
    Relayout {
        width: u32,
        height: u32,
    },
}

struct WebViewport {
    _context: fweb::ContextProxy,
    _frame: fweb::FrameProxy,
    _nav: fweb::NavigationControllerProxy,
    viewport_transform: fland::TransformId,
    viewport_content: fland::ContentId,
    border_transform: fland::TransformId,
    border_content: fland::ContentId,
    view_ref: Option<fviews::ViewRef>,
    attached: bool,
}

struct InstancePaneSurface {
    border_transform: fland::TransformId,
    border_content: fland::ContentId,
    transform: fland::TransformId,
    surface: Option<painter::CpuSurface>,
    attached: bool,
}

struct BrowserSurfaceFrame {
    _frame: fweb::FrameProxy,
    nav: fweb::NavigationControllerProxy,
    viewport_transform: fland::TransformId,
    viewport_content: fland::ContentId,
    view_ref: Option<fviews::ViewRef>,
    current_url: String,
    attached: bool,
}

struct TabBarSurface {
    transform: fland::TransformId,
    surface: Option<painter::CpuSurface>,
}

struct HirselShell {
    flatland: fland::FlatlandProxy,
    id_gen: IdGen,
    view_focuser: fviews::FocuserProxy,
    root_view_ref: fviews::ViewRef,
    _root_transform: fland::TransformId,
    ui_root_transform: fland::TransformId,
    // Permanent ordered Flatland Z-order layer buckets (atomic ReplaceChildren, <=64 per bucket)
    _layer_bg: fland::TransformId,
    layer_tiled: fland::TransformId,
    layer_floating: fland::TransformId,
    layer_fullscreen: fland::TransformId,
    layer_tab_bars: fland::TransformId,
    layer_chrome: fland::TransformId,
    layer_popup: fland::TransformId,
    layer_drag_preview: fland::TransformId,
    layer_dim: fland::TransformId,
    layer_ceremony: fland::TransformId,
    layer_input_shield: fland::TransformId,
    drag_preview_transform: fland::TransformId,
    drag_preview_content: fland::ContentId,
    input_shield_transform: fland::TransformId,
    tab_bar_surfaces: HashMap<u64, TabBarSurface>,
    pointer_op: wm_input::PointerOp,
    input_locked_flag: Arc<AtomicBool>,
    ceremony_presented_at: Option<std::time::Instant>,
    wm_custom_active: bool,
    phys_w: u32,
    phys_h: u32,

    // Background solid fill
    _bg_transform: fland::TransformId,
    bg_content: fland::ContentId,

    // Compositor-owned Top Bar (36px) + macOS-style System Menu dropdown
    top_bar_transform: fland::TransformId,
    top_bar_surface: painter::CpuSurface,
    top_bar_attached: bool,
    sys_menu_transform: fland::TransformId,
    sys_menu_surface: Option<painter::CpuSurface>,
    sys_menu_attached: bool,
    sys_menu_open: bool,

    // Split System Shell (`hirsel-sh` + optional Linux 6.1.102 AMD-SVM MicroVM)
    dev_border_transform: fland::TransformId,
    dev_border_content: fland::ContentId,
    dev_transform: fland::TransformId,
    dev_surface: Option<painter::CpuSurface>,
    dev_attached: bool,
    dev_vt: vt100::Vt100Screen,
    shell_state: ShellState,
    vm_client: Option<Arc<VmClient>>,
    extra_vms: HashMap<String, Arc<VmClient>>,
    vm_ready: bool,

    // Compositor-owned Activity Manager split pane (real Zircon telemetry + live Hirsel view)
    activity_border_transform: fland::TransformId,
    activity_border_content: fland::ContentId,
    activity_transform: fland::TransformId,
    activity_surface: Option<painter::CpuSurface>,
    activity_attached: bool,
    activity: ActivityMonitor,

    // OS-resident Hirsel compiler/evaluator + Interactive REPL + Unified Live App Internals Registry
    eval_client: Option<EvalClient>,
    repl: HirselReplState,
    app_registry: AppRegistry,
    figments_ui_tree: serde_json::Value,
    instances: instances::InstanceRegistry,
    instance_panes: HashMap<String, InstancePaneSurface>,
    shared_browser_ctx: Option<fweb::ContextProxy>,
    browser_surfaces: HashMap<String, BrowserSurfaceFrame>,
    ui_hitboxes: Vec<flatland_ui::UiHitBox>,
    focused_instance: Option<String>,
    last_title_click: Option<(String, std::time::Instant, f32, f32)>,
    wm_last_layout: Option<instances::WmLayoutPlan>,
    wm_last_good_source: String,

    // Compositor-owned unforgeable Origin/URL Bar above Web #2
    web_bar_transform: fland::TransformId,
    web_bar_surface: Option<painter::CpuSurface>,
    web_bar_attached: bool,
    powerbox_toast: String,
    ink_strokes: Vec<serde_json::Value>,
    active_theme: String,
    settings: WorkstationSettings,

    // Pure-Hirsel Figments js@1 sandbox Place
    js_client: Option<JsSandboxClient>,

    // Topmost Protected Ceremony / SAS dim backdrop + card
    dim_transform: fland::TransformId,
    dim_content: fland::ContentId,
    ceremony_transform: fland::TransformId,
    ceremony_surface: Option<painter::CpuSurface>,
    ceremony_attached: bool,

    // Native Chromium 160 WebEngine contexts
    web_provider: Option<fweb::ContextProviderProxy>,
    figments_web: Option<WebViewport>,
    untrusted_web: Option<WebViewport>,

    // Unified Pure-Hirsel Core Places (WM + Spatial Board + Autonomous Agent) + Static Assets Place
    places: PlacesClient,
    assets_client: Option<AssetsClient>,
    egress: fegress::GatewayProxy,
    acp_bus: facp::BusProxy,
    acp_broker: facp::TokenBrokerProxy,
    acp_cache: serde_json::Value,
    agent_conn_flag: Arc<AtomicBool>,
    sas_host_idx: usize,
    sas_secret_input: String,
    sas_status: String,
    untrusted_origin: String,
    clipboards: HashMap<String, String>,
    next_effect_id: u64,
    pending_effect: Option<StagedHttpEffect>,
    audit_log: Vec<String>,
    client_diag: serde_json::Value,
    present_credits: u32,
    scene_dirty: bool,
    ssh_state: Arc<Mutex<sshd::SshServerState>>,
    web_apps: Arc<Mutex<HashMap<String, String>>>,
    web_app_rev: u64,
    diag: Arc<Mutex<Vec<String>>>,
    tx: UnboundedSender<ShellMsg>,
}

fn rgba_f(r: f32, g: f32, b: f32, a: f32) -> fland::ColorRgba {
    fland::ColorRgba { red: r, green: g, blue: b, alpha: a }
}

fn generate_session_token() -> String {
    let mut bytes = [0u8; 16];
    zx::cprng_draw(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

async fn egress_health(gw: &fegress::GatewayProxy) -> Result<serde_json::Value> {
    let raw = gw.health().await.context("FIDL egress.Health")?;
    Ok(serde_json::from_str(&raw).unwrap_or_else(|_| serde_json::json!({"raw": raw})))
}

async fn egress_list_secrets(gw: &fegress::GatewayProxy) -> Result<serde_json::Value> {
    let raw = gw.list_secrets().await.context("FIDL egress.ListSecrets")?;
    Ok(serde_json::from_str(&raw).unwrap_or_else(|_| serde_json::json!({"raw": raw})))
}

async fn egress_store_secret(
    gw: &fegress::GatewayProxy,
    host: &str,
    value: &str,
    sas_authorized: bool,
) -> Result<(u16, serde_json::Value)> {
    let (status, raw) = gw
        .store_secret(host, value, sas_authorized)
        .await
        .context("FIDL egress.StoreSecret")?;
    let val = serde_json::from_str(&raw).unwrap_or_else(|_| serde_json::json!({"raw": raw}));
    Ok((status, val))
}

async fn egress_proxy(gw: &fegress::GatewayProxy, req_json: &str) -> Result<(u16, serde_json::Value)> {
    let (status, raw) = gw.proxy_(req_json).await.context("FIDL egress.Proxy")?;
    let val = serde_json::from_str(&raw).unwrap_or_else(|_| serde_json::json!({"raw": raw}));
    Ok((status, val))
}

async fn try_live_llm_plan(gw: &fegress::GatewayProxy, goal: &str) -> Option<(String, String)> {
    let meta = egress_list_secrets(gw).await.ok()?;
    let secrets = meta["secrets"].as_array()?;
    let has_anthropic = secrets
        .iter()
        .any(|s| s["host"].as_str() == Some("api.anthropic.com") && s["live"].as_bool() == Some(true));
    let has_openai = secrets
        .iter()
        .any(|s| s["host"].as_str() == Some("api.openai.com") && s["live"].as_bool() == Some(true));

    if has_anthropic {
        let req_body = serde_json::json!({
            "model": "claude-3-5-haiku-latest",
            "max_tokens": 128,
            "messages": [{"role": "user", "content": format!("In 1 short sentence, summarize plan for Hirsel-OS workstation goal: {goal}")}]
        })
        .to_string();
        let proxy_req = serde_json::json!({
            "host": "api.anthropic.com",
            "port": 443,
            "scheme": "https",
            "method": "POST",
            "path": "/v1/messages",
            "body": req_body
        })
        .to_string();
        if let Ok((200, resp)) = egress_proxy(gw, &proxy_req).await {
            if resp["http_status"].as_u64() == Some(200) {
                let text = resp["body"].as_str().unwrap_or("").chars().take(120).collect();
                return Some(("live_https_anthropic".to_string(), text));
            }
        }
    } else if has_openai {
        let req_body = serde_json::json!({
            "model": "gpt-4o-mini",
            "max_tokens": 96,
            "messages": [{"role": "user", "content": format!("In 1 short sentence, summarize plan for Hirsel-OS workstation goal: {goal}")}]
        })
        .to_string();
        let proxy_req = serde_json::json!({
            "host": "api.openai.com",
            "port": 443,
            "scheme": "https",
            "method": "POST",
            "path": "/v1/chat/completions",
            "body": req_body
        })
        .to_string();
        if let Ok((200, resp)) = egress_proxy(gw, &proxy_req).await {
            if resp["http_status"].as_u64() == Some(200) {
                let text = resp["body"].as_str().unwrap_or("").chars().take(120).collect();
                return Some(("live_https_openai".to_string(), text));
            }
        }
    }
    None
}

fn extract_origin(url: &str) -> String {
    if let Some(idx) = url.find("://") {
        let rest = &url[idx + 3..];
        let host = rest.split('/').next().unwrap_or(rest);
        format!("{}://{}", &url[..idx], host)
    } else {
        url.to_string()
    }
}


pub(crate) async fn run_main() -> Result<()> {
    info!("=== Hirsel-OS Desktop Shell starting (Flatland + Chromium 160 + FIDL egress_gw + 4 Pure-Hirsel Places + Linux 6.1.102 AMD-SVM) ===");
    let (tx, mut rx) = unbounded::<ShellMsg>();
    let diag = Arc::new(Mutex::new(vec!["starting hirsel_shell".to_string()]));
    let session_token = generate_session_token();
    let egress = connect_to_protocol::<fegress::GatewayMarker>()
        .context("connect private FIDL hirsel.egress.Gateway")?;
    let acp_bus = connect_to_protocol::<facp::BusMarker>()
        .context("connect private FIDL fuchsia.hirsel.acp.Bus")?;
    let acp_broker = connect_to_protocol::<facp::TokenBrokerMarker>()
        .context("connect private FIDL fuchsia.hirsel.acp.TokenBroker")?;

    let web_apps: Arc<Mutex<HashMap<String, String>>> = Arc::new(Mutex::new(HashMap::new()));

    http::spawn_http_server(
        7711,
        HttpRole::Figments,
        session_token.clone(),
        egress.clone(),
        acp_bus.clone(),
        acp_broker.clone(),
        tx.clone(),
        diag.clone(),
        web_apps.clone(),
    );
    http::spawn_http_server(
        7712,
        HttpRole::UntrustedWeb,
        session_token.clone(),
        egress.clone(),
        acp_bus.clone(),
        acp_broker.clone(),
        tx.clone(),
        diag.clone(),
        web_apps.clone(),
    );
    http::spawn_http_server(
        7780,
        HttpRole::HostControl,
        session_token,
        egress.clone(),
        acp_bus.clone(),
        acp_broker.clone(),
        tx.clone(),
        diag.clone(),
        web_apps.clone(),
    );

    let ssh_state = Arc::new(Mutex::new(sshd::SshServerState::load_or_init(2222)));
    sshd::spawn_ssh_server(ssh_state.clone(), tx.clone());

    let mut shell = match HirselShell::new(tx, diag.clone(), egress, acp_bus, acp_broker, ssh_state, web_apps).await {
        Ok(s) => {
            if let Ok(mut g) = diag.lock() {
                g.push("HirselShell initialized OK".to_string());
            }
            s
        }
        Err(e) => {
            let msg = format!("HirselShell::new failed: {e:#}");
            error!("{msg}");
            if let Ok(mut g) = diag.lock() {
                g.push(msg);
            }
            futures::future::pending::<()>().await;
            unreachable!();
        }
    };
    info!("Hirsel-OS Desktop Shell active! Control plane on :7711 and :7780.");

    while let Some(msg) = rx.next().await {
        shell.handle(msg).await;
    }
    Ok(())
}
