// hirsel_shell: Thin Rust Flatland Presenter + Native Chromium 160 Launcher +
// Compositor-Owned Trusted Chrome Painter + Real Tier-2 Linux 6.1.102 MicroVM (`vm-dev`) +
// Pure-Hirsel Figments `js@1` Sandbox (`hirsel-js`) + Real `egress-gw` + Fxfs `/data` Persistence.
//
// Policy & layout geometry live strictly inside the zero-ambient pure-Hirsel
// unified core Places host `/pkg/bin/hirsel-places` (places_client.rs), and
// static assets are served by pure-Hirsel `/pkg/bin/hirsel-assets` (`std.http` + `std.assets`).

mod acp_bridge;
mod activity;
mod apps;
mod assets_client;
mod eval_client;
mod flatland_ui;
mod hw;
mod instances;
mod js_client;
mod painter;
mod places_client;
mod repl;
mod script;
mod shell;
mod sshd;
mod ui_fonts;
mod vm_client;
mod vt100;
mod web_content;
mod wm_input;

use activity::{ActivityMonitor, ActivitySnapshot, ProcessHandleRef};
use anyhow::{Context, Result};
use apps::{ActivityAlert, AppRegistry};
use assets_client::AssetsClient;
use eval_client::EvalClient;
use places_client::{BoardSnapshot, PlacesClient, RectJson, ScenePlan};
use repl::HirselReplState;
use shell::{ShellBuiltin, ShellExecResponse, ShellState};
use fidl::endpoints::create_proxy;
use fidl_fuchsia_hardware_power_statecontrol as fpower;
use fidl_fuchsia_input as finput;
use fidl_fuchsia_io as fio;
use fidl_fuchsia_math as fmath;
use fidl_fuchsia_session_scene as scene;
use fidl_fuchsia_ui_composition as fland;
use fidl_fuchsia_ui_input3 as finput3;
use fidl_fuchsia_ui_pointer as fptr;
use fidl_fuchsia_ui_views as fviews;
use fidl_fuchsia_web as fweb;
use fidl_fuchsia_hirsel_acp as facp;
use fidl_fuchsia_hirsel_egress as fegress;
use fuchsia_async as fasync;
use fuchsia_component::client::connect_to_protocol;
use futures::channel::mpsc::{UnboundedSender, unbounded};
use futures::channel::oneshot;
use futures::{AsyncReadExt, AsyncWriteExt, StreamExt};
use js_client::JsSandboxClient;
use log::{error, info, warn};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use vm_client::{VmClient, VmEvent, VmExecResult};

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
struct WorkstationSettings {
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
struct StagedHttpEffect {
    host: String,
    port: u16,
    scheme: String,
    path: String,
    method: String,
}

enum ShellMsg {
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

impl HirselShell {
    async fn new(
        tx: UnboundedSender<ShellMsg>,
        diag: Arc<Mutex<Vec<String>>>,
        egress: fegress::GatewayProxy,
        acp_bus: facp::BusProxy,
        acp_broker: facp::TokenBrokerProxy,
        ssh_state: Arc<Mutex<sshd::SshServerState>>,
        web_apps: Arc<Mutex<HashMap<String, String>>>,
    ) -> Result<Self> {
        // 1. Spawn unified zero-ambient pure-Hirsel core Places (hirsel-wm + hirsel-board + hirsel-agent)
        //    and pure-Hirsel std.http + std.assets static asset server (hirsel-assets)!
        let mut places = PlacesClient::spawn()
            .await
            .context("spawn pure-Hirsel hirsel-places")?;
        if let Ok(mut g) = diag.lock() {
            g.push(format!(
                "hirsel-places (wm+board+agent, pure-Hirsel) spawned OK ({} cards)",
                places.board_latest.cards.len()
            ));
        }
        let assets_client = if std::path::Path::new("/pkg/bin/hirsel-assets").exists() {
            match AssetsClient::spawn().await {
                Ok(ac) => {
                    if let Ok(mut g) = diag.lock() {
                        g.push(format!("hirsel-assets (std.http+std.assets) spawned OK: {}", ac.banner));
                    }
                    Some(ac)
                }
                Err(e) => {
                    warn!("hirsel-assets unavailable: {e:#}");
                    if let Ok(mut g) = diag.lock() {
                        g.push(format!("hirsel-assets unavailable: {e:#}"));
                    }
                    None
                }
            }
        } else {
            None
        };

        // Restore persisted Fxfs /data/hirsel_state.json (room + 6-room theme + audit log) if present
        let mut audit_log = Vec::new();
        let mut active_theme = "darkroom".to_string();
        if let Ok(raw) = std::fs::read_to_string(STATE_PATH) {
            if let Ok(persisted) = serde_json::from_str::<PersistedState>(&raw) {
                info!("Restored persisted state from {STATE_PATH}: room={} theme={}", persisted.room, persisted.theme);
                if persisted.room == "daylight" {
                    let _ = places.send_wm("TOGGLE_ROOM").await;
                }
                active_theme = if !persisted.theme.is_empty() {
                    persisted.theme
                } else if persisted.room == "daylight" {
                    "paper".to_string()
                } else {
                    "darkroom".to_string()
                };
                audit_log = persisted.audit_log;
            }
        }

        // 2. Spawn pure-Hirsel Figments js@1 sandbox Place + OS-resident Hirsel compiler/evaluator (hirsel-eval)
        let js_client = match JsSandboxClient::spawn().await {
            Ok(j) => {
                if let Ok(mut g) = diag.lock() {
                    g.push("hirsel-js (Figments js@1) spawned OK".to_string());
                }
                Some(j)
            }
            Err(e) => {
                warn!("hirsel-js unavailable: {e:#}");
                if let Ok(mut g) = diag.lock() {
                    g.push(format!("hirsel-js unavailable: {e:#}"));
                }
                None
            }
        };

        let eval_client = if std::path::Path::new("/pkg/bin/hirsel-eval").exists() {
            match EvalClient::spawn().await {
                Ok(ev) => {
                    if let Ok(mut g) = diag.lock() {
                        g.push(format!("hirsel-eval (OS Hirsel compiler/runtime) spawned OK: {}", ev.banner));
                    }
                    Some(ev)
                }
                Err(e) => {
                    warn!("hirsel-eval unavailable: {e:#}");
                    if let Ok(mut g) = diag.lock() {
                        g.push(format!("hirsel-eval unavailable: {e:#}"));
                    }
                    None
                }
            }
        } else {
            if let Ok(mut g) = diag.lock() {
                g.push("hirsel-eval binary not bundled".to_string());
            }
            None
        };

        // 3. Spawn real Tier-2 Linux 6.1.102 AMD-SVM MicroVM host in background!
        // Handle VmEvent::EgressReq concurrently in this task so Linux virtio-net -> FIDL egress_gw
        // NEVER deadlocks while DevExec is awaiting a guest command!
        let (vm_ev_tx, mut vm_ev_rx) = unbounded::<VmEvent>();
        let agent_conn_flag = Arc::new(AtomicBool::new(places.wm_latest.agent_conn));
        let vm_holder: Arc<Mutex<Option<Arc<VmClient>>>> = Arc::new(Mutex::new(None));
        let vm_client = if std::path::Path::new("/pkg/bin/hirsel-vm-host").exists() {
            match VmClient::spawn(vm_ev_tx).await {
                Ok(v) => {
                    if let Ok(mut g) = diag.lock() {
                        g.push("hirsel-vm-host (Linux 6.1.102 AMD-SVM) spawned OK".to_string());
                    }
                    let arc_v = Arc::new(v);
                    if let Ok(mut h) = vm_holder.lock() {
                        *h = Some(Arc::clone(&arc_v));
                    }
                    Some(arc_v)
                }
                Err(e) => {
                    warn!("hirsel-vm-host unavailable: {e:#}");
                    if let Ok(mut g) = diag.lock() {
                        g.push(format!("hirsel-vm-host unavailable: {e:#}"));
                    }
                    None
                }
            }
        } else {
            if let Ok(mut g) = diag.lock() {
                g.push("hirsel-vm-host not bundled on this arch (arm64 desktop mode)".to_string());
            }
            None
        };

        let shell_tx_vm = tx.clone();
        let egress_vm = egress.clone();
        let conn_flag_vm = Arc::clone(&agent_conn_flag);
        fasync::Task::local(async move {
            while let Some(ev) = vm_ev_rx.next().await {
                match ev {
                    VmEvent::EgressReq { id, raw_http } => {
                        let allowed_conn = conn_flag_vm.load(Ordering::Relaxed);
                        let eg = egress_vm.clone();
                        let vm_opt = vm_holder.lock().ok().and_then(|g| g.clone());
                        fasync::Task::local(async move {
                            let first = raw_http.lines().next().unwrap_or("");
                            let mut parts = first.split_whitespace();
                            let method = parts.next().unwrap_or("GET");
                            let path = parts.next().unwrap_or("/");
                            let body = raw_http.split("\r\n\r\n").nth(1).unwrap_or("").trim();

                            let (status_line, json_body): (&str, String) = if !allowed_conn {
                                (
                                    "403 Forbidden",
                                    serde_json::json!({"allowed": false, "reason": "caretaker_connection_revoked"}).to_string(),
                                )
                            } else if method == "GET" && path == "/health" {
                                match egress_health(&eg).await {
                                    Ok(v) => ("200 OK", v.to_string()),
                                    Err(e) => ("502 Bad Gateway", serde_json::json!({"ok": false, "error": format!("{e:#}")}).to_string()),
                                }
                            } else if method == "POST" && path == "/proxy" {
                                match egress_proxy(&eg, body).await {
                                    Ok((200, v)) => ("200 OK", v.to_string()),
                                    Ok((403, v)) => ("403 Forbidden", v.to_string()),
                                    Ok((_, v)) => ("502 Bad Gateway", v.to_string()),
                                    Err(e) => ("502 Bad Gateway", serde_json::json!({"allowed": false, "error": format!("{e:#}")}).to_string()),
                                }
                            } else {
                                ("404 Not Found", r#"{"error":"only /health and /proxy exposed to vm-dev"}"#.to_string())
                            };
                            let resp = format!(
                                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json_body}",
                                json_body.len()
                            );
                            if let Some(vm) = vm_opt {
                                let _ = vm.send_egress_res(id, resp.as_bytes()).await;
                            }
                        })
                        .detach();
                    }
                    other => {
                        let _ = shell_tx_vm.unbounded_send(ShellMsg::VmIncoming(other));
                    }
                }
            }
        })
        .detach();

        // 4. Connect to Scene Manager & Flatland root view.
        let scene_manager = connect_to_protocol::<scene::ManagerMarker>()
            .context("connect fuchsia.session.scene.Manager")?;
        let (view_creation_token, viewport_creation_token) = new_view_creation_token_pair();
        let present_fut = scene_manager.present_root_view(viewport_creation_token);

        let flatland = connect_to_protocol::<fland::FlatlandMarker>()
            .context("connect fuchsia.ui.composition.Flatland")?;
        flatland.set_debug_name("HirselShell")?;
        let mut flatland_events = flatland.take_event_stream();
        let tx_fl = tx.clone();
        let diag_fl = diag.clone();
        fasync::Task::local(async move {
            while let Some(ev) = flatland_events.next().await {
                match ev {
                    Ok(fland::FlatlandEvent::OnNextFrameBegin { values }) => {
                        let credits = values.additional_present_credits.unwrap_or(1);
                        let _ = tx_fl.unbounded_send(ShellMsg::NextFrameBegin(credits));
                    }
                    Ok(fland::FlatlandEvent::OnError { error }) => {
                        error!("FLATLAND PROTOCOL ERROR: {error:?}");
                        if let Ok(mut g) = diag_fl.lock() {
                            g.push(format!("FLATLAND ERROR: {error:?}"));
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        error!("FLATLAND EVENT STREAM CLOSED: {e:?}");
                        break;
                    }
                }
            }
        })
        .detach();

        let mut id_gen = IdGen::new();
        let root_transform = id_gen.next_transform_id();
        flatland.create_transform(&root_transform)?;
        flatland.set_root_transform(&root_transform)?;

        let ui_root_transform = id_gen.next_transform_id();
        flatland.create_transform(&ui_root_transform)?;
        flatland.add_child(&root_transform, &ui_root_transform)?;

        let (parent_watcher, parent_watcher_req) =
            create_proxy::<fland::ParentViewportWatcherMarker>();
        let (view_focuser, view_focuser_req) = create_proxy::<fviews::FocuserMarker>();
        let (mouse_source, mouse_source_req) = create_proxy::<fptr::MouseSourceMarker>();
        let (view_identity, root_view_ref_for_kb, root_view_ref) = new_view_identity()?;

        flatland.create_view2(
            view_creation_token,
            view_identity,
            fland::ViewBoundProtocols {
                view_focuser: Some(view_focuser_req),
                mouse_source: Some(mouse_source_req),
                ..Default::default()
            },
            parent_watcher_req,
        )?;

        flatland.present(fland::PresentArgs {
            requested_presentation_time: Some(0),
            ..Default::default()
        })?;

        let layout_info = parent_watcher.get_layout().await.context("get initial Flatland layout")?;
        let _ = present_fut.await.context("present_root_view")?;

        let init_size = layout_info.logical_size.unwrap_or(fmath::SizeU { width: 1280, height: 800 });
        let width = init_size.width.max(640);
        let height = init_size.height.max(480);
        info!("Flatland root view ready: {width}x{height}");

        // Watch subsequent display resizes
        let resize_tx = tx.clone();
        fasync::Task::local(async move {
            while let Ok(info) = parent_watcher.get_layout().await {
                if let Some(sz) = info.logical_size {
                    let _ = resize_tx.unbounded_send(ShellMsg::Relayout {
                        width: sz.width.max(640),
                        height: sz.height.max(480),
                    });
                }
            }
        })
        .detach();

        // Register global KeyboardListener + MouseSource hit listener on root ViewRef
        let input_locked_flag = Arc::new(AtomicBool::new(!places.wm_latest.capture_allowed));
        spawn_keyboard_listener(
            root_view_ref_for_kb,
            tx.clone(),
            Arc::clone(&input_locked_flag),
        );
        spawn_mouse_listener(mouse_source, tx.clone());

        let mut settings = std::fs::read_to_string(SETTINGS_PATH)
            .ok()
            .and_then(|raw| serde_json::from_str::<WorkstationSettings>(&raw).ok())
            .unwrap_or_default();
        settings.ui_scale_pct = settings.ui_scale_pct.clamp(100, 200);
        settings.phys_w = width;
        settings.phys_h = height;
        let scale = (settings.ui_scale_pct as f32) / 100.0;
        let logical_w = ((width as f32) / scale).round().max(480.0) as u32;
        let logical_h = ((height as f32) / scale).round().max(360.0) as u32;
        flatland.set_scale(&ui_root_transform, &fmath::VecF { x: scale, y: scale })?;

        // Sync initial scaled display dimensions into pure-Hirsel hirsel-wm (via hirsel-places)
        let _ = places.send_wm(&format!("RESIZE {logical_w} {logical_h}")).await?;

        // Permanent ordered Flatland Z-order layer buckets (created once, strictly bottom-to-top):
        //   bg < tiled < floating < fullscreen < tab_bars < chrome < popup < drag_preview
        //      < dim < ceremony < input_shield (topmost when SAS/ceremony locked!)
        let layer_bg = id_gen.next_transform_id();
        let layer_tiled = id_gen.next_transform_id();
        let layer_floating = id_gen.next_transform_id();
        let layer_fullscreen = id_gen.next_transform_id();
        let layer_tab_bars = id_gen.next_transform_id();
        let layer_chrome = id_gen.next_transform_id();
        let layer_popup = id_gen.next_transform_id();
        let layer_drag_preview = id_gen.next_transform_id();
        let layer_dim = id_gen.next_transform_id();
        let layer_ceremony = id_gen.next_transform_id();
        let layer_input_shield = id_gen.next_transform_id();
        for tid in [
            layer_bg,
            layer_tiled,
            layer_tab_bars,
            layer_floating,
            layer_fullscreen,
            layer_chrome,
            layer_popup,
            layer_drag_preview,
            layer_dim,
            layer_ceremony,
            layer_input_shield,
        ] {
            flatland.create_transform(&tid)?;
            flatland.add_child(&ui_root_transform, &tid)?;
        }

        // Translucent drag-resize preview outline (zero hit regions -> non-interactive)
        let drag_preview_transform = id_gen.next_transform_id();
        let drag_preview_content = id_gen.next_content_id();
        flatland.create_transform(&drag_preview_transform)?;
        flatland.create_filled_rect(&drag_preview_content)?;
        flatland.set_content(&drag_preview_transform, &drag_preview_content)?;

        // Preallocated full-screen input shield attached strictly topmost during SAS/Ceremony lock
        let input_shield_transform = id_gen.next_transform_id();
        flatland.create_transform(&input_shield_transform)?;
        flatland.set_infinite_hit_region(
            &input_shield_transform,
            fland::HitTestInteraction::Default,
        )?;

        // Background solid rect
        let bg_transform = id_gen.next_transform_id();
        let bg_content = id_gen.next_content_id();
        flatland.create_transform(&bg_transform)?;
        flatland.create_filled_rect(&bg_content)?;
        flatland.set_content(&bg_transform, &bg_content)?;
        flatland.add_child(&layer_bg, &bg_transform)?;

        // Top 44px compositor-owned trust bar with explicit hit region so clicks never fall through
        let top_bar_transform = id_gen.next_transform_id();
        let top_bar_content = id_gen.next_content_id();
        flatland.create_transform(&top_bar_transform)?;
        let top_bar_surface = painter::CpuSurface::new(
            "hirsel-top-bar",
            logical_w,
            TOP_BAR_H,
            &flatland,
            top_bar_content,
            fland::BlendMode::Src,
        )
        .await
        .context("allocate top bar surface")?;
        flatland.set_content(&top_bar_transform, &top_bar_surface.content_id)?;
        flatland.set_translation(&top_bar_transform, &fmath::Vec_ { x: 0, y: 0 })?;
        flatland.set_hit_regions(
            &top_bar_transform,
            &[fland::HitRegion {
                region: fmath::RectF { x: 0.0, y: 0.0, width: logical_w as f32, height: TOP_BAR_H as f32 },
                hit_test: fland::HitTestInteraction::Default,
            }],
        )?;

        let sys_menu_transform = id_gen.next_transform_id();
        flatland.create_transform(&sys_menu_transform)?;

        // Dev pane transforms (attached lazily when show_dev=true)
        let dev_border_transform = id_gen.next_transform_id();
        let dev_border_content = id_gen.next_content_id();
        flatland.create_transform(&dev_border_transform)?;
        flatland.create_filled_rect(&dev_border_content)?;
        flatland.set_content(&dev_border_transform, &dev_border_content)?;

        let dev_transform = id_gen.next_transform_id();
        flatland.create_transform(&dev_transform)?;

        // Activity Manager split pane transforms (attached lazily when show_activity=true)
        let activity_border_transform = id_gen.next_transform_id();
        let activity_border_content = id_gen.next_content_id();
        flatland.create_transform(&activity_border_transform)?;
        flatland.create_filled_rect(&activity_border_content)?;
        flatland.set_content(&activity_border_transform, &activity_border_content)?;

        let activity_transform = id_gen.next_transform_id();
        flatland.create_transform(&activity_transform)?;

        let activity = ActivityMonitor::new();
        let shell_state = ShellState::load();
        let app_registry = AppRegistry::load();

        // Background 1.5s refresh tick (only refreshes/repaints when Activity Manager pane is visible!)
        let tick_tx = tx.clone();
        fasync::Task::local(async move {
            loop {
                fasync::Timer::new(std::time::Duration::from_millis(1500)).await;
                if tick_tx.unbounded_send(ShellMsg::ActivityTick).is_err() {
                    break;
                }
            }
        })
        .detach();

        let web_bar_transform = id_gen.next_transform_id();
        flatland.create_transform(&web_bar_transform)?;

        let ink_strokes: Vec<serde_json::Value> = std::fs::read_to_string(INK_PATH)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();

        let mut dev_vt = vt100::Vt100Screen::new(56, 18);
        dev_vt.push_line("[hirsel-shell] Starting Tier-2 Linux 6.1.102 AMD-SVM VT100 MicroVM...");

        // Protected Ceremony / SAS dim backdrop + card transforms (always topmost!)
        let dim_transform = id_gen.next_transform_id();
        let dim_content = id_gen.next_content_id();
        flatland.create_transform(&dim_transform)?;
        flatland.create_filled_rect(&dim_content)?;
        flatland.set_content(&dim_transform, &dim_content)?;

        let ceremony_transform = id_gen.next_transform_id();
        flatland.create_transform(&ceremony_transform)?;

        // Connect to Native Chromium 160 WebEngine ContextProvider
        let web_provider = match connect_to_protocol::<fweb::ContextProviderMarker>() {
            Ok(p) => {
                info!("Connected to fuchsia.web.ContextProvider (Native Chromium 160)");
                Some(p)
            }
            Err(e) => {
                warn!("WebEngine ContextProvider unavailable: {e:?}");
                None
            }
        };

        let mut shell = Self {
            flatland,
            id_gen,
            view_focuser,
            root_view_ref,
            _root_transform: root_transform,
            ui_root_transform,
            _layer_bg: layer_bg,
            layer_tiled,
            layer_floating,
            layer_fullscreen,
            layer_tab_bars,
            layer_chrome,
            layer_popup,
            layer_drag_preview,
            layer_dim,
            layer_ceremony,
            layer_input_shield,
            drag_preview_transform,
            drag_preview_content,
            input_shield_transform,
            tab_bar_surfaces: HashMap::new(),
            pointer_op: wm_input::PointerOp::Default,
            input_locked_flag,
            ceremony_presented_at: None,
            wm_custom_active: false,
            phys_w: width,
            phys_h: height,
            _bg_transform: bg_transform,
            bg_content,
            top_bar_transform,
            top_bar_surface,
            top_bar_attached: false,
            sys_menu_transform,
            sys_menu_surface: None,
            sys_menu_attached: false,
            sys_menu_open: false,
            dev_border_transform,
            dev_border_content,
            dev_transform,
            dev_surface: None,
            dev_attached: false,
            dev_vt,
            shell_state,
            vm_client,
            extra_vms: HashMap::new(),
            vm_ready: false,
            activity_border_transform,
            activity_border_content,
            activity_transform,
            activity_surface: None,
            activity_attached: false,
            activity,
            eval_client,
            repl: HirselReplState::load(),
            app_registry,
            figments_ui_tree: serde_json::json!({}),
            instances: instances::InstanceRegistry::load(),
            instance_panes: HashMap::new(),
            shared_browser_ctx: None,
            browser_surfaces: HashMap::new(),
            ui_hitboxes: Vec::new(),
            focused_instance: None,
            last_title_click: None,
            wm_last_layout: None,
            wm_last_good_source: instances::BUILTIN_WM_HIRSEL.to_string(),
            web_bar_transform,
            web_bar_surface: None,
            web_bar_attached: false,
            powerbox_toast: String::new(),
            ink_strokes,
            active_theme,
            settings,
            js_client,
            dim_transform,
            dim_content,
            ceremony_transform,
            ceremony_surface: None,
            ceremony_attached: false,
            web_provider,
            figments_web: None,
            untrusted_web: None,
            places,
            assets_client,
            egress,
            acp_bus,
            acp_broker,
            acp_cache: serde_json::json!({}),
            agent_conn_flag,
            sas_host_idx: 0,
            sas_secret_input: String::new(),
            sas_status: String::new(),
            untrusted_origin: "http://127.0.0.1:7712".to_string(),
            clipboards: HashMap::new(),
            next_effect_id: 1,
            pending_effect: None,
            audit_log,
            client_diag: serde_json::json!(null),
            present_credits: 0,
            scene_dirty: true,
            ssh_state,
            web_apps,
            web_app_rev: 0,
            diag,
            tx,
        };

        // Launch Native Chromium 160 Context #1 for Figments Shell
        if let Err(e) = shell.launch_web_context("figments", "http://127.0.0.1:7711/").await {
            error!("Failed to launch Figments Chromium context: {e:?}");
        }

        // Prime real Zircon Activity telemetry + run live-editable Hirsel apps once at boot!
        let _ = shell.collect_activity().await;
        if shell.eval_client.is_some() {
            let _ = shell.run_live_app("shell").await;
            let _ = shell.run_live_app("activity").await;
            let _ = shell.run_live_app("applet_monitor").await;
            // Seed built-in system `ui@1` units (`counter`, `mon`, `browser`, `activity`, `wm`)
            // into `/data/units/` if not already customized on disk.
            for (bname, bsrc) in instances::BUILTIN_SYSTEM_UNITS {
                if !shell.repl.units.contains_key(*bname) {
                    shell.repl.record_compiled_unit(bname, (*bsrc).to_string(), None);
                }
            }
            let saved_units: Vec<(String, String)> = shell
                .repl
                .units
                .iter()
                .map(|(n, r)| (n.clone(), r.source.clone()))
                .collect();
            for (uname, usrc) in saved_units {
                let r = shell.compile_hirsel_unit(&uname, &usrc).await;
                if r["ok"].as_bool() != Some(true) {
                    warn!("Startup compile of unit `{uname}` failed: {r}");
                }
                if uname == "wm" && r["ok"].as_bool() != Some(true) {
                    warn!("Persisted /data/units/wm.hirsel failed invariant guard; restoring built-in wm");
                    let _ = shell.compile_hirsel_unit("wm", instances::BUILTIN_WM_HIRSEL).await;
                }
            }
            shell.wm_custom_active = shell
                .repl
                .units
                .get("wm")
                .map(|u| u.source.trim() != instances::BUILTIN_WM_HIRSEL.trim())
                .unwrap_or(false);
            shell.shell_state.units_count = shell.repl.units.len();

            // Hydrate any persisted live UI instances from `/data/instances.json`
            // and register Flatland instances in pure-Hirsel `hirsel-wm`.
            let persisted: Vec<instances::UiInstance> = shell.instances.instances.clone();
            for inst in persisted {
                if inst.target == instances::RenderTarget::Flatland {
                    let placement = if inst.wm_floating { "floating" } else { "tiled" };
                    let ws = if (1..=4).contains(&inst.workspace) { inst.workspace } else { 1 };
                    let domain = if inst.unit == "browser" { "browser_pane" } else { "native_unit" };
                    let _ = shell
                        .places
                        .send_wm2(&["WIN_ADD", &inst.id, domain, placement])
                        .await;
                    if ws != 1 {
                        let ws_s = ws.to_string();
                        let _ = shell.places.send_wm2(&["WS_MOVE", &ws_s, &inst.id]).await;
                    }
                    if inst.wm_floating {
                        let xs = inst.x.max(0).to_string();
                        let ys = inst.y.max(TOP_BAR_H as i32).to_string();
                        let ws_px = inst.w.max(240).to_string();
                        let hs_px = inst.h.max(160).to_string();
                        let _ = shell
                            .places
                            .send_wm2(&["FLOAT_SET", &inst.id, &xs, &ys, &ws_px, &hs_px])
                            .await;
                    }
                }
                let _ = shell.dispatch_instance_event(&inst.id, "init", "", "").await;
            }
        }
        let locked = shell.places.wm_latest.sas || shell.places.wm_latest.outbox.status == "staged";
        shell.input_locked_flag.store(locked, Ordering::Release);

        // First scene commit will flush as soon as OnNextFrameBegin delivers credits (immediately after initial present)
        Ok(shell)
    }

    fn persist_state(&self) {
        use std::io::Write as _;
        let st = PersistedState {
            room: self.places.wm_latest.room.clone(),
            theme: self.active_theme.clone(),
            audit_log: self.audit_log.clone(),
        };
        if let Ok(json) = serde_json::to_string_pretty(&st) {
            match std::fs::File::create(STATE_PATH) {
                Ok(mut f) => {
                    if let Err(e) = f.write_all(json.as_bytes()).and_then(|_| f.sync_all()) {
                        warn!("persist_state sync_all failed: {e}");
                        if let Ok(mut g) = self.diag.lock() {
                            g.push(format!("persist_state write/sync err: {e}"));
                        }
                    }
                }
                Err(e) => {
                    warn!("persist_state create({STATE_PATH}) failed: {e}");
                    if let Ok(mut g) = self.diag.lock() {
                        g.push(format!("persist_state create err: {e}"));
                    }
                }
            }
        }
    }

    fn push_dev_log(&mut self, line: String) {
        for part in line.lines() {
            let trimmed = part.trim_end();
            if trimmed.is_empty() {
                continue;
            }
            self.dev_vt.push_line(trimmed);
            self.shell_state.push_output(trimmed);
        }
    }

    fn persist_ink(&self) {
        use std::io::Write as _;
        if let Ok(json) = serde_json::to_string(&self.ink_strokes) {
            if let Ok(mut f) = std::fs::File::create(INK_PATH) {
                let _ = f.write_all(json.as_bytes()).and_then(|_| f.sync_all());
            }
        }
    }

    fn persist_settings(&self) {
        use std::io::Write as _;
        if let Ok(json) = serde_json::to_string_pretty(&self.settings) {
            if let Ok(mut f) = std::fs::File::create(SETTINGS_PATH) {
                let _ = f.write_all(json.as_bytes()).and_then(|_| f.sync_all());
            }
        }
    }

    fn build_web_svc_dir(&self) -> Result<fidl::endpoints::ClientEnd<fio::DirectoryMarker>> {
        let tx = self.tx.clone();
        wm_input::spawn_allowlisted_web_svc_dir(
            Arc::clone(&self.input_locked_flag),
            move |action| match action {
                wm_input::GlobalKeyAction::WmCmd(cmd) => {
                    let _ = tx.unbounded_send(ShellMsg::WmCommand { cmd, reply: None });
                }
                wm_input::GlobalKeyAction::ToggleActivity => {
                    let _ = tx.unbounded_send(ShellMsg::WmCommand {
                        cmd: "TOGGLE_ACTIVITY".into(),
                        reply: None,
                    });
                    let _ = tx.unbounded_send(ShellMsg::ActivityTick);
                }
                wm_input::GlobalKeyAction::StageDemoEffect => {
                    let _ = tx.unbounded_send(ShellMsg::StageEffect {
                        effect: StagedHttpEffect {
                            host: "127.0.0.1".into(),
                            port: 7780,
                            scheme: "http".into(),
                            path: "/_hirsel/echo-target".into(),
                            method: "POST".into(),
                        },
                        cost_micros: 250_000,
                        summary: "POST_/repos/Ascending-AI/figments/pulls".into(),
                        reply: None,
                    });
                }
            },
        )
    }

    async fn launch_web_context(&mut self, domain: &'static str, url: &str) -> Result<()> {
        let provider = match &self.web_provider {
            Some(p) => p.clone(),
            None => return Ok(()),
        };

        let svc_client = self
            .build_web_svc_dir()
            .context("build allowlisted /svc with Keyboard proxy for WebEngine Context")?;

        let (context, context_server) = create_proxy::<fweb::ContextMarker>();
        provider.create(
            fweb::CreateContextParams {
                service_directory: Some(svc_client),
                features: Some(
                    fweb::ContextFeatureFlags::NETWORK | fweb::ContextFeatureFlags::KEYBOARD,
                ),
                user_agent_product: Some(format!("HirselOS-{domain}")),
                user_agent_version: Some("0.1".to_string()),
                ..Default::default()
            },
            context_server,
        )?;

        let (frame, frame_server) = create_proxy::<fweb::FrameMarker>();
        context.create_frame_with_params(
            fweb::CreateFrameParams {
                debug_name: Some(format!("hirsel-{domain}")),
                ..Default::default()
            },
            frame_server,
        )?;

        let (view_creation_token, viewport_creation_token) = new_view_creation_token_pair();
        frame.create_view2(fweb::CreateView2Args {
            view_creation_token: Some(view_creation_token),
            ..Default::default()
        })?;

        let (nav, nav_server) = create_proxy::<fweb::NavigationControllerMarker>();
        frame.get_navigation_controller(nav_server)?;
        let nav_clone = nav.clone();
        let target_url = url.to_string();
        fasync::Task::local(async move {
            match nav_clone.load_url(&target_url, fweb::LoadUrlParams::default()).await {
                Ok(Ok(())) => info!("Chromium ({domain}) loaded {target_url}"),
                Ok(Err(e)) => warn!("Chromium ({domain}) load_url err: {e:?}"),
                Err(e) => warn!("Chromium ({domain}) load_url fidl err: {e:?}"),
            }
        })
        .detach();

        let (child_watcher, child_watcher_req) = create_proxy::<fland::ChildViewWatcherMarker>();
        let viewport_content = self.id_gen.next_content_id();
        let viewport_transform = self.id_gen.next_transform_id();
        let border_content = self.id_gen.next_content_id();
        let border_transform = self.id_gen.next_transform_id();

        let init_rect = &self.places.wm_latest.layout.figments;
        self.flatland.create_viewport(
            &viewport_content,
            viewport_creation_token,
            &fland::ViewportProperties {
                logical_size: Some(fmath::SizeU {
                    width: init_rect.w.max(64) as u32,
                    height: init_rect.h.max(64) as u32,
                }),
                ..Default::default()
            },
            child_watcher_req,
        )?;
        self.flatland.create_transform(&viewport_transform)?;
        self.flatland.set_content(&viewport_transform, &viewport_content)?;

        self.flatland.create_transform(&border_transform)?;
        self.flatland.create_filled_rect(&border_content)?;
        self.flatland.set_content(&border_transform, &border_content)?;

        let tx_ref = self.tx.clone();
        fasync::Task::local(async move {
            if let Ok(view_ref) = child_watcher.get_view_ref().await {
                let _ = tx_ref.unbounded_send(ShellMsg::ChildViewRef { domain, view_ref });
            }
        })
        .detach();

        let vp = WebViewport {
            _context: context,
            _frame: frame,
            _nav: nav,
            viewport_transform,
            viewport_content,
            border_transform,
            border_content,
            view_ref: None,
            attached: false,
        };
        if domain == "figments" {
            self.figments_web = Some(vp);
        } else {
            self.untrusted_web = Some(vp);
        }
        info!("Launched Native Chromium 160 context `{domain}` -> {url}");
        Ok(())
    }

    async fn ensure_shared_browser_ctx(&mut self) -> Result<Option<fweb::ContextProxy>> {
        if let Some(ref ctx) = self.shared_browser_ctx {
            return Ok(Some(ctx.clone()));
        }
        let Some(provider) = self.web_provider.clone() else {
            return Ok(None);
        };
        let svc_client = self
            .build_web_svc_dir()
            .context("build allowlisted /svc with Keyboard proxy for shared browser Context")?;
        let (context, context_server) = create_proxy::<fweb::ContextMarker>();
        provider.create(
            fweb::CreateContextParams {
                service_directory: Some(svc_client),
                features: Some(
                    fweb::ContextFeatureFlags::NETWORK | fweb::ContextFeatureFlags::KEYBOARD,
                ),
                user_agent_product: Some("HirselOS-BrowserPane".to_string()),
                user_agent_version: Some("0.1".to_string()),
                ..Default::default()
            },
            context_server,
        )?;
        self.shared_browser_ctx = Some(context.clone());
        Ok(Some(context))
    }

    async fn ensure_browser_surface(
        &mut self,
        surface_id: &str,
        url: &str,
        w: u32,
        h: u32,
    ) -> Result<bool> {
        if let Some(existing) = self.browser_surfaces.get_mut(surface_id) {
            if !url.is_empty() && existing.current_url != url {
                existing.current_url = url.to_string();
                let nav = existing.nav.clone();
                let u = url.to_string();
                fasync::Task::local(async move {
                    let _ = nav.load_url(&u, fweb::LoadUrlParams::default()).await;
                })
                .detach();
            }
            return Ok(true);
        }
        let Some(ctx) = self.ensure_shared_browser_ctx().await? else {
            return Ok(false);
        };
        let (frame, frame_server) = create_proxy::<fweb::FrameMarker>();
        ctx.create_frame_with_params(
            fweb::CreateFrameParams {
                debug_name: Some(format!("hirsel-ui-{surface_id}")),
                ..Default::default()
            },
            frame_server,
        )?;
        let (view_creation_token, viewport_creation_token) = new_view_creation_token_pair();
        frame.create_view2(fweb::CreateView2Args {
            view_creation_token: Some(view_creation_token),
            ..Default::default()
        })?;
        let (nav, nav_server) = create_proxy::<fweb::NavigationControllerMarker>();
        frame.get_navigation_controller(nav_server)?;
        if !url.is_empty() {
            let nav_clone = nav.clone();
            let u = url.to_string();
            fasync::Task::local(async move {
                let _ = nav_clone.load_url(&u, fweb::LoadUrlParams::default()).await;
            })
            .detach();
        }
        let (child_watcher, child_watcher_req) = create_proxy::<fland::ChildViewWatcherMarker>();
        let viewport_content = self.id_gen.next_content_id();
        let viewport_transform = self.id_gen.next_transform_id();
        self.flatland.create_viewport(
            &viewport_content,
            viewport_creation_token,
            &fland::ViewportProperties {
                logical_size: Some(fmath::SizeU { width: w.max(64), height: h.max(64) }),
                ..Default::default()
            },
            child_watcher_req,
        )?;
        self.flatland.create_transform(&viewport_transform)?;
        self.flatland.set_content(&viewport_transform, &viewport_content)?;
        let tx_ref = self.tx.clone();
        let sid_ref = surface_id.to_string();
        fasync::Task::local(async move {
            if let Ok(view_ref) = child_watcher.get_view_ref().await {
                let _ = tx_ref.unbounded_send(ShellMsg::BrowserViewRef {
                    surface_id: sid_ref,
                    view_ref,
                });
            }
        })
        .detach();
        self.browser_surfaces.insert(
            surface_id.to_string(),
            BrowserSurfaceFrame {
                _frame: frame,
                nav,
                viewport_transform,
                viewport_content,
                view_ref: None,
                current_url: url.to_string(),
                attached: false,
            },
        );
        Ok(true)
    }

    async fn respawn_eval_client(&mut self) {
        if let Some(old) = self.eval_client.take() {
            old.kill();
        }
        match EvalClient::spawn().await {
            Ok(mut fresh) => {
                for (uname, urec) in &self.repl.units {
                    let _ = fresh.compile_unit(uname, &urec.source).await;
                }
                self.eval_client = Some(fresh);
            }
            Err(e) => warn!("Failed to respawn hirsel-eval after timeout: {e:#}"),
        }
    }

    async fn evaluate_wm_layout(&mut self, plan: &ScenePlan) -> Option<instances::WmLayoutPlan> {
        // Never run user-editable `wm` code while SAS or Approval Ceremony is locked!
        if !self.wm_custom_active || plan.sas || plan.outbox.status == "staged" {
            return None;
        }
        let flatland_ids = self.instances.flatland_ids();
        let stdin = instances::build_wm_stdin(
            plan.w as u32,
            plan.h as u32,
            TOP_BAR_H,
            plan.split_x_pct as u32,
            plan.split_y_pct as u32,
            &plan.focused,
            plan.sas,
            &plan.room,
            plan.layout.vm_dev.is_some(),
            plan.layout.activity.is_some(),
            plan.layout.web.is_some(),
            &flatland_ids,
        );
        let run_res = match self.eval_client.as_mut() {
            Some(ev) => ev.run_unit_bounded("wm", &stdin, 8 * 1024 * 1024, 500).await,
            None => return None,
        };
        let res = match run_res {
            Ok(r) => r,
            Err(e) => {
                warn!("Custom `wm` unit failed/timed out ({e:#}); respawning hirsel-eval and falling back to hirsel-wm");
                self.respawn_eval_client().await;
                return None;
            }
        };
        if !res.ok {
            return None;
        }
        let json_out = res.json_out?;
        let wm_plan = instances::WmLayoutPlan::from_json(&json_out).ok()?;
        let pane_refs: Vec<&str> = flatland_ids.iter().map(|s| s.as_str()).collect();
        if wm_plan
            .validate_normal(plan.w as i32, plan.h as i32, TOP_BAR_H as i32, &pane_refs)
            .is_err()
        {
            return None;
        }
        if plan.sas && wm_plan.validate_sas_locked().is_err() {
            return None;
        }
        Some(wm_plan)
    }

    fn release_web_viewport(&self, vp: WebViewport) {
        let zero = fland::ContentId { value: 0 };
        let _ = self.flatland.set_hit_regions(&vp.border_transform, &[]);
        let _ = self.flatland.set_content(&vp.border_transform, &zero);
        let _ = self.flatland.release_filled_rect(&vp.border_content);
        let _ = self.flatland.release_transform(&vp.border_transform);
        let _ = self.flatland.set_content(&vp.viewport_transform, &zero);
        let fut = self.flatland.release_viewport(&vp.viewport_content);
        fasync::Task::local(async move {
            let _ = fut.await;
        })
        .detach();
        let _ = self.flatland.release_transform(&vp.viewport_transform);
    }

    /// Explicitly release Flatland images, transforms, and embedded browser viewports
    /// ONLY when an instance is truly closed or moved out of Flatland (never on hide/tab/ws switch!).
    fn destroy_instance_resources(&mut self, id: &str) {
        let zero = fland::ContentId { value: 0 };
        if let Some(p) = self.instance_panes.remove(id) {
            if let Some(surf) = p.surface {
                surf.release(&self.flatland);
            }
            let _ = self.flatland.set_hit_regions(&p.border_transform, &[]);
            let _ = self.flatland.set_content(&p.transform, &zero);
            let _ = self.flatland.release_transform(&p.transform);
            let _ = self.flatland.set_content(&p.border_transform, &zero);
            let _ = self.flatland.release_filled_rect(&p.border_content);
            let _ = self.flatland.release_transform(&p.border_transform);
        }
        let prefix = format!("{id}::");
        let doomed_keys: Vec<String> = self
            .browser_surfaces
            .keys()
            .filter(|k| k.as_str() == id || k.starts_with(&prefix))
            .cloned()
            .collect();
        for k in doomed_keys {
            if let Some(bs) = self.browser_surfaces.remove(&k) {
                let _ = self.flatland.set_content(&bs.viewport_transform, &zero);
                let fut = self.flatland.release_viewport(&bs.viewport_content);
                fasync::Task::local(async move {
                    let _ = fut.await;
                })
                .detach();
                let _ = self.flatland.release_transform(&bs.viewport_transform);
            }
        }
    }

    fn place_border_and_inner(
        flatland: &fland::FlatlandProxy,
        border_transform: &fland::TransformId,
        border_content: &fland::ContentId,
        inner_transform: &fland::TransformId,
        rect: &RectJson,
        color: fland::ColorRgba,
        is_floating: bool,
    ) -> Result<()> {
        let bx = (rect.x as i32 - BORDER_PX).max(0);
        let by = (rect.y as i32 - BORDER_PX).max(TOP_BAR_H as i32);
        let bw = rect.w as u32 + (BORDER_PX as u32) * 2;
        let bh = rect.h as u32 + (BORDER_PX as u32) * 2;
        flatland.set_solid_fill(border_content, &color, &fmath::SizeU { width: bw, height: bh })?;
        flatland.set_translation(border_transform, &fmath::Vec_ { x: bx, y: by })?;
        flatland.set_translation(
            inner_transform,
            &fmath::Vec_ { x: rect.x as i32, y: rect.y as i32 },
        )?;
        if is_floating {
            let g = wm_input::RESIZE_STRIP_OUTER_PX;
            flatland.set_hit_regions(
                border_transform,
                &[fland::HitRegion {
                    region: fmath::RectF {
                        x: -g,
                        y: -g,
                        width: (bw as f32) + g * 2.0,
                        height: (bh as f32) + g * 2.0,
                    },
                    hit_test: fland::HitTestInteraction::Default,
                }],
            )?;
        } else {
            flatland.set_hit_regions(border_transform, &[])?;
        }
        Ok(())
    }

    /// Detects a double-click on a window's title bar (within 450ms and 16px).
    /// Callers route the toggle to `hirsel-wm` (`TOGGLE_FULLSCREEN <id>`).
    fn check_title_double_click(&mut self, window_id: &str, x: f32, y: f32) -> bool {
        let now = std::time::Instant::now();
        let is_dbl = self
            .last_title_click
            .as_ref()
            .map(|(id, ts, lx, ly)| {
                id == window_id
                    && now.duration_since(*ts) <= std::time::Duration::from_millis(450)
                    && (x - *lx).abs() <= 16.0
                    && (y - *ly).abs() <= 16.0
            })
            .unwrap_or(false);
        if is_dbl {
            self.last_title_click = None;
            true
        } else {
            self.last_title_click = Some((window_id.to_string(), now, x, y));
            false
        }
    }

    fn apply_move_preview_offset(&self, win_id: &str, r: &RectJson) -> RectJson {
        if let wm_input::PointerOp::MoveFloating {
            win_id: ref target,
            cur_x,
            cur_y,
            moved: true,
            ..
        } = self.pointer_op
        {
            if target == win_id {
                return RectJson {
                    x: cur_x.max(0) as u64,
                    y: cur_y.max(TOP_BAR_H as i32) as u64,
                    w: r.w,
                    h: r.h,
                };
            }
        }
        r.clone()
    }

    fn push_unique_transform(list: &mut Vec<fland::TransformId>, tid: fland::TransformId) {
        if !list.iter().any(|t| t.value == tid.value) && list.len() < 64 {
            list.push(tid);
        }
    }

    async fn apply_scene(&mut self) -> Result<()> {
        if self.present_credits == 0 {
            self.scene_dirty = true;
            return Ok(());
        }
        self.scene_dirty = false;
        let mut plan = self.places.wm_latest.clone();
        let sw = (plan.w as u32).max(320);
        let sh = (plan.h as u32).max(240);
        let locked = plan.sas || plan.outbox.status == "staged";
        self.input_locked_flag.store(locked, Ordering::Release);

        // Whole-OS 6-room palette (synced between Flatland compositor, vm-dev, and Figments!)
        let theme = self.active_theme.clone();
        let pal = painter::palette_for(&theme);
        let bg_col = painter::rgba_to_f(pal.ground);
        self.flatland.set_solid_fill(&self.bg_content, &bg_col, &fmath::SizeU { width: sw, height: sh })?;

        // Re-create top bar surface if screen width changed (explicitly releasing old image!)
        if self.top_bar_surface.width != sw {
            let cid = self.id_gen.next_content_id();
            let new_surf = painter::CpuSurface::new(
                "hirsel-top-bar",
                sw,
                TOP_BAR_H,
                &self.flatland,
                cid,
                fland::BlendMode::Src,
            )
            .await?;
            self.flatland.set_content(&self.top_bar_transform, &new_surf.content_id)?;
            self.flatland.set_hit_regions(
                &self.top_bar_transform,
                &[fland::HitRegion {
                    region: fmath::RectF { x: 0.0, y: 0.0, width: sw as f32, height: TOP_BAR_H as f32 },
                    hit_test: fland::HitTestInteraction::Default,
                }],
            )?;
            let old = std::mem::replace(&mut self.top_bar_surface, new_surf);
            old.release(&self.flatland);
        }
        if locked {
            self.pointer_op = wm_input::PointerOp::Default;
            self.sys_menu_open = false;
        }
        let toast = self.powerbox_toast.clone();
        let menu_open = self.sys_menu_open;
        self.top_bar_surface
            .paint_with(|c| painter::paint_top_bar(c, &plan, &theme, &toast, menu_open));

        // ── LOCK-FIRST FAST PATH (SAS / Approval Ceremony) ──────────────────────
        // Attach full-screen dim, ceremony card, and topmost `SetInfiniteHitRegion`
        // input shield + clear auto-focus & claim root focus BEFORE touching any
        // untrusted pane or user-editable `wm` unit!
        if locked {
            self.flatland.replace_children(&self.layer_chrome, &[self.top_bar_transform])?;
            self.top_bar_attached = true;
            self.flatland.replace_children(&self.layer_popup, &[])?;
            self.sys_menu_attached = false;
            self.flatland.replace_children(&self.layer_drag_preview, &[])?;

            if let Some(ref cr) = plan.layout.ceremony {
                let cw = cr.w.max(240) as u32;
                let ch = cr.h.max(160) as u32;
                let need_alloc = self
                    .ceremony_surface
                    .as_ref()
                    .map(|s| s.width != cw || s.height != ch)
                    .unwrap_or(true);
                if need_alloc {
                    let cid = self.id_gen.next_content_id();
                    let surf = painter::CpuSurface::new(
                        "hirsel-ceremony",
                        cw,
                        ch,
                        &self.flatland,
                        cid,
                        fland::BlendMode::SrcOver,
                    )
                    .await?;
                    self.flatland.set_content(&self.ceremony_transform, &surf.content_id)?;
                    if let Some(old) = self.ceremony_surface.replace(surf) {
                        old.release(&self.flatland);
                    }
                }
                if let Some(ref surf) = self.ceremony_surface {
                    let host = SAS_HOSTS[self.sas_host_idx % SAS_HOSTS.len()];
                    let slen = self.sas_secret_input.len();
                    let stxt = self.sas_status.clone();
                    surf.paint_with(|c| painter::paint_ceremony_card(c, &plan, host, slen, &stxt));
                }
                // Full-screen dim scrim (0..sw, 0..sh) so even top bar cannot be clicked around during lock
                self.flatland.set_solid_fill(
                    &self.dim_content,
                    &rgba_f(0.04, 0.03, 0.02, 0.62),
                    &fmath::SizeU { width: sw, height: sh },
                )?;
                self.flatland.set_translation(&self.dim_transform, &fmath::Vec_ { x: 0, y: 0 })?;
                self.flatland.set_translation(
                    &self.ceremony_transform,
                    &fmath::Vec_ { x: cr.x as i32, y: cr.y as i32 },
                )?;
                self.flatland.replace_children(&self.layer_dim, &[self.dim_transform])?;
                self.flatland.replace_children(&self.layer_ceremony, &[self.ceremony_transform])?;
                self.flatland
                    .replace_children(&self.layer_input_shield, &[self.input_shield_transform])?;
                self.ceremony_attached = true;
            }
            self.apply_focus(&plan);
            self.present_credits = self.present_credits.saturating_sub(1);
            self.flatland.present(fland::PresentArgs {
                requested_presentation_time: Some(0),
                ..Default::default()
            })?;
            return Ok(());
        }

        // Unlocked: clear lockdown layers immediately
        self.flatland.replace_children(&self.layer_dim, &[])?;
        self.flatland.replace_children(&self.layer_ceremony, &[])?;
        self.flatland.replace_children(&self.layer_input_shield, &[])?;
        self.ceremony_attached = false;

        // Optional custom live-editable `/data/units/wm.hirsel` override (only when user customized `wm`)
        let custom_wm_layout = self.evaluate_wm_layout(&plan).await;
        self.wm_last_layout = custom_wm_layout.clone();

        // Build effective visible placement list from either custom `wm` override or pure-Hirsel `hirsel-wm`
        let effective_windows: Vec<places_client::PlacedWinJson> = if let Some(ref wl) = custom_wm_layout {
            let mut list = Vec::new();
            let mut z = 1u64;
            if let Some(r) = wl.figments {
                plan.layout.figments = RectJson { x: r.x as u64, y: r.y as u64, w: r.w as u64, h: r.h as u64 };
                list.push(places_client::PlacedWinJson {
                    id: "figments".into(),
                    domain: "figments".into(),
                    ws: plan.active_ws,
                    placement: "tiled".into(),
                    layer: "tiled".into(),
                    visible: true,
                    focused: plan.focused == "figments",
                    tabbed: false,
                    col: 0,
                    tab_idx: 0,
                    tab_count: 1,
                    x: r.x as u64,
                    y: r.y as u64,
                    w: r.w as u64,
                    h: r.h as u64,
                    z,
                });
                z += 1;
            }
            if let Some(r) = wl.vm_dev {
                plan.layout.vm_dev = Some(RectJson { x: r.x as u64, y: r.y as u64, w: r.w as u64, h: r.h as u64 });
                list.push(places_client::PlacedWinJson {
                    id: "vm_dev".into(),
                    domain: "vm_dev".into(),
                    ws: plan.active_ws,
                    placement: "tiled".into(),
                    layer: "tiled".into(),
                    visible: true,
                    focused: plan.focused == "vm_dev",
                    tabbed: false,
                    col: 1,
                    tab_idx: 0,
                    tab_count: 1,
                    x: r.x as u64,
                    y: r.y as u64,
                    w: r.w as u64,
                    h: r.h as u64,
                    z,
                });
                z += 1;
            }
            if let Some(r) = wl.activity {
                plan.layout.activity = Some(RectJson { x: r.x as u64, y: r.y as u64, w: r.w as u64, h: r.h as u64 });
                list.push(places_client::PlacedWinJson {
                    id: "activity".into(),
                    domain: "activity".into(),
                    ws: plan.active_ws,
                    placement: "tiled".into(),
                    layer: "tiled".into(),
                    visible: true,
                    focused: plan.focused == "activity",
                    tabbed: false,
                    col: 1,
                    tab_idx: 0,
                    tab_count: 1,
                    x: r.x as u64,
                    y: r.y as u64,
                    w: r.w as u64,
                    h: r.h as u64,
                    z,
                });
                z += 1;
            }
            if let Some(r) = wl.web {
                plan.layout.web = Some(RectJson { x: r.x as u64, y: r.y as u64, w: r.w as u64, h: r.h as u64 });
                list.push(places_client::PlacedWinJson {
                    id: "web_untrusted".into(),
                    domain: "web_untrusted".into(),
                    ws: plan.active_ws,
                    placement: "tiled".into(),
                    layer: "tiled".into(),
                    visible: true,
                    focused: plan.focused == "web_untrusted",
                    tabbed: false,
                    col: 1,
                    tab_idx: 0,
                    tab_count: 1,
                    x: r.x as u64,
                    y: r.y as u64,
                    w: r.w as u64,
                    h: r.h as u64,
                    z,
                });
                z += 1;
            }
            for (pid, r) in &wl.panes {
                list.push(places_client::PlacedWinJson {
                    id: pid.clone(),
                    domain: "native_unit".into(),
                    ws: plan.active_ws,
                    placement: "tiled".into(),
                    layer: "tiled".into(),
                    visible: true,
                    focused: plan.focused == *pid || self.focused_instance.as_deref() == Some(pid.as_str()),
                    tabbed: false,
                    col: 1,
                    tab_idx: 0,
                    tab_count: 1,
                    x: r.x as u64,
                    y: r.y as u64,
                    w: r.w as u64,
                    h: r.h as u64,
                    z,
                });
                z += 1;
            }
            list
        } else {
            let mut list: Vec<places_client::PlacedWinJson> =
                plan.windows.iter().filter(|w| w.visible && w.w > 0 && w.h > 0).cloned().collect();
            list.sort_by_key(|w| w.z);
            list
        };

        // Lazily spawn isolated Chromium Context #2 when web pane is visible
        if effective_windows.iter().any(|w| w.id == "web_untrusted") && self.untrusted_web.is_none() {
            if let Err(e) =
                self.launch_web_context("web_untrusted", "http://127.0.0.1:7712/untrusted").await
            {
                error!("Failed to launch untrusted Chromium context: {e:?}");
            }
        }

        let mut tiled_children: Vec<fland::TransformId> = Vec::new();
        let mut floating_children: Vec<fland::TransformId> = Vec::new();
        let mut fullscreen_children: Vec<fland::TransformId> = Vec::new();
        let mut tab_bar_children: Vec<fland::TransformId> = Vec::new();
        let mut chrome_children: Vec<fland::TransformId> = Vec::new();
        let mut popup_children: Vec<fland::TransformId> = Vec::new();
        let mut drag_children: Vec<fland::TransformId> = Vec::new();

        self.dev_attached = false;
        self.activity_attached = false;
        self.web_bar_attached = false;
        if let Some(ref mut fig) = self.figments_web {
            fig.attached = false;
        }
        if let Some(ref mut web) = self.untrusted_web {
            web.attached = false;
        }
        for p in self.instance_panes.values_mut() {
            p.attached = false;
        }
        for bs in self.browser_surfaces.values_mut() {
            bs.attached = false;
        }

        let mut new_hitboxes: Vec<flatland_ui::UiHitBox> = Vec::new();

        for pw in &effective_windows {
            let base_rect = RectJson { x: pw.x, y: pw.y, w: pw.w, h: pw.h };
            let r = self.apply_move_preview_offset(&pw.id, &base_rect);
            let is_floating = pw.layer == "floating";
            let bucket: &mut Vec<fland::TransformId> = match pw.layer.as_str() {
                "fullscreen" => &mut fullscreen_children,
                "floating" => &mut floating_children,
                _ => &mut tiled_children,
            };

            match pw.id.as_str() {
                "figments" => {
                    if let Some(ref mut fig) = self.figments_web {
                        let col = if plan.focused == "figments" {
                            painter::rgba_to_f(pal.cobalt)
                        } else {
                            painter::rgba_to_f(pal.line_strong)
                        };
                        self.flatland.set_viewport_properties(
                            &fig.viewport_content,
                            &fland::ViewportProperties {
                                logical_size: Some(fmath::SizeU {
                                    width: r.w.max(64) as u32,
                                    height: r.h.max(64) as u32,
                                }),
                                ..Default::default()
                            },
                        )?;
                        Self::place_border_and_inner(
                            &self.flatland,
                            &fig.border_transform,
                            &fig.border_content,
                            &fig.viewport_transform,
                            &r,
                            col,
                            is_floating,
                        )?;
                        Self::push_unique_transform(bucket, fig.border_transform);
                        Self::push_unique_transform(bucket, fig.viewport_transform);
                        fig.attached = true;
                    }
                }
                "vm_dev" => {
                    let rw = r.w.max(64) as u32;
                    let rh = r.h.max(64) as u32;
                    let need_alloc = self
                        .dev_surface
                        .as_ref()
                        .map(|s| s.width != rw || s.height != rh)
                        .unwrap_or(true);
                    if need_alloc {
                        let cid = self.id_gen.next_content_id();
                        let surf = painter::CpuSurface::new(
                            "hirsel-shell-pane",
                            rw,
                            rh,
                            &self.flatland,
                            cid,
                            fland::BlendMode::Src,
                        )
                        .await?;
                        self.flatland.set_content(&self.dev_transform, &surf.content_id)?;
                        if let Some(old) = self.dev_surface.replace(surf) {
                            old.release(&self.flatland);
                        }
                    }
                    let cols = (rw.saturating_sub(32) / 8).max(24) as usize;
                    let rows = (rh.saturating_sub(84) / 15).max(8) as usize;
                    self.dev_vt.resize(cols, rows);
                    let shell_cols = painter::shell_cols_for_width(rw);
                    self.shell_state.reflow_for_cols(shell_cols);
                    if let Some(ref surf) = self.dev_surface {
                        surf.paint_with(|c| {
                            painter::paint_shell_pane(c, &plan, &theme, &self.shell_state, self.vm_ready)
                        });
                    }
                    let col = if plan.focused == "vm_dev" {
                        painter::rgba_to_f(pal.sap)
                    } else {
                        painter::rgba_to_f(pal.line_strong)
                    };
                    Self::place_border_and_inner(
                        &self.flatland,
                        &self.dev_border_transform,
                        &self.dev_border_content,
                        &self.dev_transform,
                        &r,
                        col,
                        is_floating,
                    )?;
                    Self::push_unique_transform(bucket, self.dev_border_transform);
                    Self::push_unique_transform(bucket, self.dev_transform);
                    self.dev_attached = true;
                }
                "activity" => {
                    let rw = r.w.max(64) as u32;
                    let rh = r.h.max(64) as u32;
                    let need_alloc = self
                        .activity_surface
                        .as_ref()
                        .map(|s| s.width != rw || s.height != rh)
                        .unwrap_or(true);
                    if need_alloc {
                        let cid = self.id_gen.next_content_id();
                        let surf = painter::CpuSurface::new(
                            "hirsel-activity",
                            rw,
                            rh,
                            &self.flatland,
                            cid,
                            fland::BlendMode::Src,
                        )
                        .await?;
                        self.flatland.set_content(&self.activity_transform, &surf.content_id)?;
                        if let Some(old) = self.activity_surface.replace(surf) {
                            old.release(&self.flatland);
                        }
                    }
                    if let Some(ref surf) = self.activity_surface {
                        surf.paint_with(|c| {
                            painter::paint_activity_pane(
                                c,
                                &plan,
                                &theme,
                                &self.activity.latest,
                                &self.app_registry.activity_view,
                            )
                        });
                    }
                    let col = if plan.focused == "activity" {
                        painter::rgba_to_f(pal.cobalt)
                    } else {
                        painter::rgba_to_f(pal.line_strong)
                    };
                    Self::place_border_and_inner(
                        &self.flatland,
                        &self.activity_border_transform,
                        &self.activity_border_content,
                        &self.activity_transform,
                        &r,
                        col,
                        is_floating,
                    )?;
                    Self::push_unique_transform(bucket, self.activity_border_transform);
                    Self::push_unique_transform(bucket, self.activity_transform);
                    self.activity_attached = true;
                }
                "web_untrusted" => {
                    if let Some(ref mut web) = self.untrusted_web {
                        let col = if plan.focused == "web_untrusted" {
                            painter::rgba_to_f(pal.ochre)
                        } else {
                            painter::rgba_to_f(pal.line_strong)
                        };
                        let wb_w = r.w.max(64) as u32;
                        let need_bar = self
                            .web_bar_surface
                            .as_ref()
                            .map(|s| s.width != wb_w)
                            .unwrap_or(true);
                        if need_bar {
                            let cid = self.id_gen.next_content_id();
                            let surf = painter::CpuSurface::new(
                                "hirsel-web-origin-bar",
                                wb_w,
                                WEB_BAR_H,
                                &self.flatland,
                                cid,
                                fland::BlendMode::Src,
                            )
                            .await?;
                            self.flatland.set_content(&self.web_bar_transform, &surf.content_id)?;
                            if let Some(old) = self.web_bar_surface.replace(surf) {
                                old.release(&self.flatland);
                            }
                        }
                        if let Some(ref surf) = self.web_bar_surface {
                            let orig = self.untrusted_origin.clone();
                            let foc = plan.focused == "web_untrusted";
                            surf.paint_with(|c| painter::paint_web_origin_bar(c, &theme, &orig, foc));
                        }
                        let inner_h = (r.h as u32).saturating_sub(WEB_BAR_H).max(64);
                        self.flatland.set_viewport_properties(
                            &web.viewport_content,
                            &fland::ViewportProperties {
                                logical_size: Some(fmath::SizeU { width: wb_w, height: inner_h }),
                                ..Default::default()
                            },
                        )?;
                        Self::place_border_and_inner(
                            &self.flatland,
                            &web.border_transform,
                            &web.border_content,
                            &web.viewport_transform,
                            &r,
                            col,
                            is_floating,
                        )?;
                        self.flatland.set_translation(
                            &self.web_bar_transform,
                            &fmath::Vec_ { x: r.x as i32, y: r.y as i32 },
                        )?;
                        self.flatland.set_hit_regions(
                            &self.web_bar_transform,
                            &[fland::HitRegion {
                                region: fmath::RectF {
                                    x: 0.0,
                                    y: 0.0,
                                    width: wb_w as f32,
                                    height: WEB_BAR_H as f32,
                                },
                                hit_test: fland::HitTestInteraction::Default,
                            }],
                        )?;
                        self.flatland.set_translation(
                            &web.viewport_transform,
                            &fmath::Vec_ { x: r.x as i32, y: r.y as i32 + WEB_BAR_H as i32 },
                        )?;
                        Self::push_unique_transform(bucket, web.border_transform);
                        Self::push_unique_transform(bucket, self.web_bar_transform);
                        Self::push_unique_transform(bucket, web.viewport_transform);
                        self.web_bar_attached = true;
                        web.attached = true;
                    }
                }
                inst_id => {
                    let Some(inst) = self.instances.get(inst_id).cloned() else {
                        continue;
                    };
                    if inst.target != instances::RenderTarget::Flatland {
                        continue;
                    }
                    let rw = r.w.max(64) as u32;
                    let rh = r.h.max(64) as u32;
                    if !self.instance_panes.contains_key(inst_id) {
                        let border_transform = self.id_gen.next_transform_id();
                        let border_content = self.id_gen.next_content_id();
                        let transform = self.id_gen.next_transform_id();
                        self.flatland.create_transform(&border_transform)?;
                        self.flatland.create_filled_rect(&border_content)?;
                        self.flatland.set_content(&border_transform, &border_content)?;
                        self.flatland.create_transform(&transform)?;
                        self.instance_panes.insert(
                            inst_id.to_string(),
                            InstancePaneSurface {
                                border_transform,
                                border_content,
                                transform,
                                surface: None,
                                attached: false,
                            },
                        );
                    }
                    let need_alloc = self
                        .instance_panes
                        .get(inst_id)
                        .and_then(|p| p.surface.as_ref())
                        .map(|s| s.width != rw || s.height != rh)
                        .unwrap_or(true);
                    if need_alloc {
                        let cid = self.id_gen.next_content_id();
                        let surf = painter::CpuSurface::new(
                            &format!("hirsel-ui-{inst_id}"),
                            rw,
                            rh,
                            &self.flatland,
                            cid,
                            fland::BlendMode::Src,
                        )
                        .await?;
                        if let Some(p) = self.instance_panes.get_mut(inst_id) {
                            self.flatland.set_content(&p.transform, &surf.content_id)?;
                            if let Some(old) = p.surface.replace(surf) {
                                old.release(&self.flatland);
                            }
                        }
                    }
                    let is_focused = plan.focused == inst_id
                        || self.focused_instance.as_deref() == Some(inst_id);
                    let mut pane_surfaces: Vec<flatland_ui::SurfaceSlot> = Vec::new();
                    let rect_lr = instances::LayoutRect {
                        x: r.x as i32,
                        y: r.y as i32,
                        w: rw as i32,
                        h: rh as i32,
                    };
                    if let Some(p) = self.instance_panes.get(inst_id)
                        && let Some(ref surf) = p.surface
                    {
                        let mut out_opt = None;
                        surf.paint_with(|c| {
                            out_opt = Some(flatland_ui::paint_instance_pane(
                                c,
                                rect_lr,
                                &inst,
                                &self.instances,
                                is_focused,
                                &theme,
                            ));
                        });
                        if let Some(out) = out_opt {
                            new_hitboxes.extend(out.hitboxes);
                            pane_surfaces.extend(out.surfaces);
                        }
                        let col = if is_focused {
                            painter::rgba_to_f(pal.cobalt)
                        } else {
                            painter::rgba_to_f(pal.line_strong)
                        };
                        Self::place_border_and_inner(
                            &self.flatland,
                            &p.border_transform,
                            &p.border_content,
                            &p.transform,
                            &r,
                            col,
                            is_floating,
                        )?;
                        Self::push_unique_transform(bucket, p.border_transform);
                        Self::push_unique_transform(bucket, p.transform);
                    }
                    if let Some(p) = self.instance_panes.get_mut(inst_id) {
                        p.attached = true;
                    }
                    // Attach embedded browser surfaces inside the SAME layer bucket as their host pane!
                    for slot in pane_surfaces {
                        if slot.kind == "browser" && slot.w >= 64 && slot.h >= 64 {
                            if self
                                .ensure_browser_surface(
                                    &slot.surface_id,
                                    &slot.url,
                                    slot.w as u32,
                                    slot.h as u32,
                                )
                                .await
                                .unwrap_or(false)
                                && let Some(bs) = self.browser_surfaces.get_mut(&slot.surface_id)
                            {
                                let _ = self.flatland.set_viewport_properties(
                                    &bs.viewport_content,
                                    &fland::ViewportProperties {
                                        logical_size: Some(fmath::SizeU {
                                            width: slot.w as u32,
                                            height: slot.h as u32,
                                        }),
                                        ..Default::default()
                                    },
                                );
                                let _ = self.flatland.set_translation(
                                    &bs.viewport_transform,
                                    &fmath::Vec_ { x: slot.x, y: slot.y },
                                );
                                Self::push_unique_transform(bucket, bs.viewport_transform);
                                bs.attached = true;
                            }
                        }
                    }
                }
            }
        }
        self.ui_hitboxes = new_hitboxes;

        // Column Tab Bars (`plan.tab_bars`) into `layer_tab_bars` (only when not using legacy custom `wm` override)
        if custom_wm_layout.is_none() {
            for tb in &plan.tab_bars {
                let tw = tb.w.max(64) as u32;
                let th = tb.h.max(20) as u32;
                if !self.tab_bar_surfaces.contains_key(&tb.col) {
                    let transform = self.id_gen.next_transform_id();
                    self.flatland.create_transform(&transform)?;
                    self.tab_bar_surfaces.insert(
                        tb.col,
                        TabBarSurface { transform, surface: None },
                    );
                }
                let need_alloc = self
                    .tab_bar_surfaces
                    .get(&tb.col)
                    .and_then(|s| s.surface.as_ref())
                    .map(|s| s.width != tw || s.height != th)
                    .unwrap_or(true);
                if need_alloc {
                    let cid = self.id_gen.next_content_id();
                    let surf = painter::CpuSurface::new(
                        &format!("hirsel-tab-bar-{}", tb.col),
                        tw,
                        th,
                        &self.flatland,
                        cid,
                        fland::BlendMode::Src,
                    )
                    .await?;
                    if let Some(tbs) = self.tab_bar_surfaces.get_mut(&tb.col) {
                        self.flatland.set_content(&tbs.transform, &surf.content_id)?;
                        if let Some(old) = tbs.surface.replace(surf) {
                            old.release(&self.flatland);
                        }
                    }
                }
                if let Some(tbs) = self.tab_bar_surfaces.get(&tb.col) {
                    if let Some(ref surf) = tbs.surface {
                        surf.paint_with(|c| painter::paint_tab_bar(c, tb, &theme));
                    }
                    self.flatland.set_translation(
                        &tbs.transform,
                        &fmath::Vec_ { x: tb.x as i32, y: tb.y as i32 },
                    )?;
                    self.flatland.set_hit_regions(
                        &tbs.transform,
                        &[fland::HitRegion {
                            region: fmath::RectF {
                                x: 0.0,
                                y: 0.0,
                                width: tw as f32,
                                height: th as f32,
                            },
                            hit_test: fland::HitTestInteraction::Default,
                        }],
                    )?;
                    Self::push_unique_transform(&mut tab_bar_children, tbs.transform);
                }
            }
        }

        // Top Bar into `layer_chrome`
        chrome_children.push(self.top_bar_transform);
        self.top_bar_attached = true;

        // macOS-style System Menu dropdown into `layer_popup`
        if self.sys_menu_open {
            if self.sys_menu_surface.is_none() {
                let cid = self.id_gen.next_content_id();
                let surf = painter::CpuSurface::new(
                    "hirsel-sys-menu",
                    painter::SYS_MENU_W,
                    painter::SYS_MENU_H,
                    &self.flatland,
                    cid,
                    fland::BlendMode::SrcOver,
                )
                .await?;
                self.flatland.set_content(&self.sys_menu_transform, &surf.content_id)?;
                self.sys_menu_surface = Some(surf);
            }
            if let Some(ref surf) = self.sys_menu_surface {
                surf.paint_with(|c| painter::paint_system_menu(c, &theme));
            }
            self.flatland.set_translation(
                &self.sys_menu_transform,
                &fmath::Vec_ { x: painter::SYS_MENU_X, y: painter::SYS_MENU_Y },
            )?;
            self.flatland.set_infinite_hit_region(
                &self.sys_menu_transform,
                fland::HitTestInteraction::Default,
            )?;
            popup_children.push(self.sys_menu_transform);
            self.sys_menu_attached = true;
        } else {
            let _ = self.flatland.set_hit_regions(&self.sys_menu_transform, &[]);
            self.sys_menu_attached = false;
        }

        // Translucent outline drag-resize preview into `layer_drag_preview`
        if let wm_input::PointerOp::ResizeFloating { cur_x, cur_y, cur_w, cur_h, .. } =
            self.pointer_op
        {
            let mut fill = painter::rgba_to_f(pal.cobalt);
            fill.alpha = 0.24;
            self.flatland.set_solid_fill(
                &self.drag_preview_content,
                &fill,
                &fmath::SizeU { width: cur_w.max(64) as u32, height: cur_h.max(64) as u32 },
            )?;
            self.flatland.set_translation(
                &self.drag_preview_transform,
                &fmath::Vec_ { x: cur_x.max(0), y: cur_y.max(TOP_BAR_H as i32) },
            )?;
            drag_children.push(self.drag_preview_transform);
        }

        // Atomic Z-order bucket commits via `ReplaceChildren`
        self.flatland.replace_children(&self.layer_tiled, &tiled_children)?;
        self.flatland.replace_children(&self.layer_tab_bars, &tab_bar_children)?;
        self.flatland.replace_children(&self.layer_floating, &floating_children)?;
        self.flatland.replace_children(&self.layer_fullscreen, &fullscreen_children)?;
        self.flatland.replace_children(&self.layer_chrome, &chrome_children)?;
        self.flatland.replace_children(&self.layer_popup, &popup_children)?;
        self.flatland.replace_children(&self.layer_drag_preview, &drag_children)?;

        // Enforce focus strictly according to pure-Hirsel hirsel-wm!
        self.apply_focus(&plan);

        // Single atomic Flatland commit (consuming 1 present credit)
        self.present_credits = self.present_credits.saturating_sub(1);
        self.flatland.present(fland::PresentArgs {
            requested_presentation_time: Some(0),
            ..Default::default()
        })?;
        Ok(())
    }

    fn apply_focus(&self, plan: &ScenePlan) {
        let locked = plan.sas || plan.outbox.status == "staged";
        let child_ref: Option<&fviews::ViewRef> = if locked {
            None
        } else {
            match plan.focused.as_str() {
                "trusted_chrome" | "vm_dev" | "activity" | "" => None,
                "figments" => self.figments_web.as_ref().and_then(|w| w.view_ref.as_ref()),
                "web_untrusted" => self.untrusted_web.as_ref().and_then(|w| w.view_ref.as_ref()),
                other => {
                    let prefix = format!("{other}::");
                    self.browser_surfaces
                        .iter()
                        .find(|(k, bs)| bs.attached && (k.as_str() == other || k.starts_with(&prefix)))
                        .and_then(|(_, bs)| bs.view_ref.as_ref())
                }
            }
        };

        if let Some(vr) = child_ref {
            if let Ok(dup) = vr.reference.duplicate_handle(zx::Rights::SAME_RIGHTS) {
                let fut = self.view_focuser.set_auto_focus(fviews::FocuserSetAutoFocusRequest {
                    view_ref: Some(fviews::ViewRef { reference: dup }),
                    ..Default::default()
                });
                fasync::Task::local(async move {
                    let _ = fut.await;
                })
                .detach();
            }
            if let Ok(dup2) = vr.reference.duplicate_handle(zx::Rights::SAME_RIGHTS) {
                let fut = self.view_focuser.request_focus(fviews::ViewRef { reference: dup2 });
                fasync::Task::local(async move {
                    let _ = fut.await;
                })
                .detach();
            }
        } else {
            // Clear auto-focus BEFORE reclaiming root focus so Scenic never fights us!
            let clear_fut =
                self.view_focuser.set_auto_focus(fviews::FocuserSetAutoFocusRequest::default());
            let focuser = self.view_focuser.clone();
            let root_dup = self.root_view_ref.reference.duplicate_handle(zx::Rights::SAME_RIGHTS).ok();
            fasync::Task::local(async move {
                let _ = clear_fut.await;
                if let Some(dup) = root_dup {
                    let _ = focuser.request_focus(fviews::ViewRef { reference: dup }).await;
                }
            })
            .detach();
        }
    }

    async fn run_dev_exec(&mut self, cmd: String) -> Result<VmExecResult> {
        self.push_dev_log(format!("vm-dev# {cmd}"));
        if self.dev_attached {
            let _ = self.apply_scene().await;
        }
        let Some(vm) = self.vm_client.clone() else {
            return Err(anyhow::anyhow!("vm-dev MicroVM host not running"));
        };
        let res = vm.exec(&cmd).await?;
        self.push_dev_log(res.stdout.clone());
        if self.dev_attached {
            let _ = self.apply_scene().await;
        }
        Ok(res)
    }

    async fn collect_activity(&mut self) -> ActivitySnapshot {
        let self_proc = fuchsia_runtime::process_self();
        let mut refs: Vec<ProcessHandleRef<'_>> = vec![
            ProcessHandleRef {
                name: "hirsel_shell",
                role: "Flatland Compositor & Session Host",
                tier: "host",
                restartable: false,
                process: &self_proc,
            },
            ProcessHandleRef {
                name: "hirsel-places",
                role: "Pure-Hirsel Core Places (wm + board + agent)",
                tier: "place",
                restartable: false,
                process: self.places.process(),
            },
        ];
        if let Some(ref ac) = self.assets_client {
            refs.push(ProcessHandleRef {
                name: "hirsel-assets",
                role: "Pure-Hirsel std.http + std.assets Server",
                tier: "place",
                restartable: true,
                process: ac.process(),
            });
        }
        if let Some(ref j) = self.js_client {
            refs.push(ProcessHandleRef {
                name: "hirsel-js",
                role: "Pure-Hirsel js@1 Sandbox",
                tier: "place",
                restartable: true,
                process: j.process(),
            });
        }
        if let Some(ref ev) = self.eval_client {
            refs.push(ProcessHandleRef {
                name: "hirsel-eval",
                role: "OS Hirsel Compiler & Evaluator",
                tier: "runtime",
                restartable: true,
                process: ev.process(),
            });
        }
        if let Some(ref vm) = self.vm_client {
            refs.push(ProcessHandleRef {
                name: "hirsel-vm-host",
                role: "Tier-2 Linux 6.1.102 MicroVM",
                tier: "microvm",
                restartable: false,
                process: vm.process(),
            });
        }
        let extra_names: Vec<String> = self.extra_vms.keys().cloned().collect();
        for n in &extra_names {
            if let Some(v) = self.extra_vms.get(n) {
                refs.push(ProcessHandleRef {
                    name: n.as_str(),
                    role: "Extra Linux MicroVM",
                    tier: "microvm",
                    restartable: false,
                    process: v.process(),
                });
            }
        }
        let egress_ok = egress_health(&self.egress).await.is_ok();
        if let Ok(raw) = self.acp_bus.list_providers().await {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
                self.acp_cache = v;
            }
        }
        let fig_up = self.figments_web.is_some();
        let web_up = self.untrusted_web.is_some();
        self.activity.refresh(&refs, egress_ok, fig_up, web_up, &self.acp_cache).await
    }

    async fn restart_place(&mut self, name: &str) -> Result<serde_json::Value> {
        let new_koid = match name {
            "hirsel-board" => {
                let _ = self.places.board_reset().await?;
                self.places.process().koid().map(|x| x.raw_koid()).unwrap_or(0)
            }
            "vm-codex" | "vm-claude" | "vm-antigravity" => {
                let _ = self.acp_bus.control("vm_stop", name).await;
                let booted = self.acp_bus.control("vm_boot", name).await.unwrap_or_default();
                let v: serde_json::Value = serde_json::from_str(&booted).unwrap_or_default();
                v["vm_koid"].as_u64().unwrap_or(0)
            }
            "hirsel-agent" => {
                let _ = self.places.agent_reset().await?;
                self.places.process().koid().map(|x| x.raw_koid()).unwrap_or(0)
            }
            "hirsel-assets" => {
                let fresh = AssetsClient::spawn().await?;
                let k = fresh.process().koid().map(|x| x.raw_koid()).unwrap_or(0);
                self.assets_client = Some(fresh);
                k
            }
            "hirsel-js" => {
                let fresh = JsSandboxClient::spawn().await?;
                let k = fresh.process().koid().map(|x| x.raw_koid()).unwrap_or(0);
                self.js_client = Some(fresh);
                k
            }
            "hirsel-eval" => {
                let mut fresh = EvalClient::spawn().await?;
                let k = fresh.process().koid().map(|x| x.raw_koid()).unwrap_or(0);
                for (uname, urec) in &self.repl.units {
                    let _ = fresh.compile_unit(uname, &urec.source).await;
                }
                self.eval_client = Some(fresh);
                k
            }
            "hirsel_shell" | "hirsel-wm" | "hirsel-places" => {
                return Err(anyhow::anyhow!(
                    "`{name}` is a critical trusted compositor/WM process and cannot be killed from Activity Manager"
                ));
            }
            other => {
                return Err(anyhow::anyhow!("`{other}` is not a restartable Place"));
            }
        };
        self.audit_log.push(format!("activity RESTART {name} -> koid={new_koid}"));
        self.persist_state();
        let snap = self.collect_activity().await;
        if self.activity_attached {
            let _ = self.apply_scene().await;
        }
        Ok(serde_json::json!({
            "ok": true,
            "restarted": name,
            "new_koid": new_koid,
            "processes": snap.processes.len(),
        }))
    }

    fn settings_public_json(&self) -> serde_json::Value {
        serde_json::json!({
            "wifi_enabled": self.settings.wifi_enabled,
            "wifi_ssid": self.settings.wifi_ssid,
            "wifi_security": self.settings.wifi_security,
            "wifi_saved": self.settings.wifi_saved,
            "net_mode": self.settings.net_mode,
            "dns_primary": self.settings.dns_primary,
            "dns_secondary": self.settings.dns_secondary,
            "ui_scale_pct": self.settings.ui_scale_pct,
            "phys_w": self.phys_w,
            "phys_h": self.phys_h,
        })
    }

    fn build_tree_and_stdin(&self) -> (serde_json::Value, String) {
        let inp = script::TreeInputs {
            plan: &self.places.wm_latest,
            phys_w: self.phys_w,
            phys_h: self.phys_h,
            ui_scale_pct: self.settings.ui_scale_pct,
            active_theme: &self.active_theme,
            activity: &self.activity.latest,
            shell: &self.shell_state,
            board: &self.places.board_latest,
            app_registry: &self.app_registry,
            ink_count: self.ink_strokes.len(),
            audit_log: &self.audit_log,
            figments_ui: &self.figments_ui_tree,
            vm_ready: self.vm_ready,
            untrusted_origin: &self.untrusted_origin,
            powerbox_toast: &self.powerbox_toast,
            settings_json: self.settings_public_json(),
            acp_json: self.acp_cache.clone(),
        };
        let mut tree = script::build_os_tree(&inp);
        if self.places.wm_latest.capture_allowed {
            if let Some(obj) = tree.as_object_mut() {
                obj.insert("instances".to_string(), self.instances.to_json_list());
                obj.insert("wm".to_string(), self.wm_status_json());
            }
        }
        let stdin = script::encode_hirsel_stdin(&inp, &tree);
        (tree, stdin)
    }

    async fn apply_ui_scale(&mut self, pct: u32) {
        let clamped = pct.clamp(100, 200);
        if clamped != self.settings.ui_scale_pct {
            self.settings.ui_scale_pct = clamped;
            self.settings.phys_w = self.phys_w;
            self.settings.phys_h = self.phys_h;
            self.persist_settings();
            let scale = (self.settings.ui_scale_pct as f32) / 100.0;
            let lw = ((self.phys_w as f32) / scale).round().max(480.0) as u32;
            let lh = ((self.phys_h as f32) / scale).round().max(360.0) as u32;
            let _ = self.flatland.set_scale(&self.ui_root_transform, &fmath::VecF { x: scale, y: scale });
            if self.places.send_wm(&format!("RESIZE {lw} {lh}")).await.is_ok() {
                let _ = self.apply_scene().await;
            }
        }
    }

    async fn apply_theme_room(&mut self, theme: &str) -> bool {
        let valid = matches!(
            theme,
            "darkroom" | "paper" | "folio" | "gallery" | "blueprint" | "conservatory"
        );
        if !valid {
            return false;
        }
        self.active_theme = theme.to_string();
        let want_daylight = matches!(theme, "paper" | "folio" | "gallery");
        if (want_daylight && self.places.wm_latest.room != "daylight")
            || (!want_daylight && self.places.wm_latest.room == "daylight")
        {
            let _ = self.places.send_wm("TOGGLE_ROOM").await;
        }
        self.persist_state();
        let _ = self.apply_scene().await;
        true
    }

    async fn apply_wm_open_close(&mut self, app: &str, mode: &str) -> serde_json::Value {
        let norm = app.trim().to_ascii_lowercase();
        let (toggle_cmd, is_open, domain) = match norm.as_str() {
            "shell" | "vm_dev" | "vm-dev" | "terminal" => {
                ("TOGGLE_DEV", self.places.wm_latest.layout.vm_dev.is_some(), "vm_dev")
            }
            "activity" | "tasks" | "monitor" => {
                ("TOGGLE_ACTIVITY", self.places.wm_latest.layout.activity.is_some(), "activity")
            }
            "web" | "web_untrusted" | "browser" => {
                ("TOGGLE_WEB", self.places.wm_latest.layout.web.is_some(), "web_untrusted")
            }
            "figments" | "canvas" => {
                let _ = self.places.send_wm("FOCUS figments").await;
                let _ = self.apply_scene().await;
                return serde_json::json!({ "ok": true, "app": "figments", "focused": self.places.wm_latest.focused });
            }
            "settings" => {
                self.settings.settings_open_seq = self.settings.settings_open_seq.wrapping_add(1);
                return serde_json::json!({ "ok": true, "app": "settings", "settings_open_seq": self.settings.settings_open_seq });
            }
            other => {
                return serde_json::json!({ "ok": false, "error": format!("unknown app `{other}`") });
            }
        };

        let should_toggle = match mode {
            "open" => !is_open,
            "close" => is_open,
            "toggle" => true,
            _ => false,
        };
        if should_toggle {
            let _ = self.places.send_wm(toggle_cmd).await;
            if domain == "activity" && self.places.wm_latest.layout.activity.is_some() {
                let _ = self.collect_activity().await;
            }
        }
        if mode == "open" || mode == "focus" {
            let _ = self.places.send_wm(&format!("FOCUS {domain}")).await;
        }
        let _ = self.apply_scene().await;
        serde_json::json!({
            "ok": true,
            "app": norm,
            "mode": mode,
            "focused": self.places.wm_latest.focused,
        })
    }

    fn find_free_card_slot(&self, w: u64, h: u64) -> (u64, u64) {
        let pad = 16u64;
        for row in 0..8u64 {
            for col in 0..4u64 {
                let x = 24 + col * 288;
                let y = 420 + row * 120;
                let overlaps = self.places.board_latest.cards.iter().any(|c| {
                    let ax2 = x + w + pad;
                    let ay2 = y + h + pad;
                    let bx2 = c.x + c.w + pad;
                    let by2 = c.y + c.h + pad;
                    x < bx2 && c.x < ax2 && y < by2 && c.y < ay2
                });
                if !overlaps {
                    return (x, y);
                }
            }
        }
        let n = self.places.board_latest.cards.len() as u64;
        (24 + (n % 4) * 288, 420 + (n / 4) * 120)
    }

    async fn apply_hirsel_ops(
        &mut self,
        ops: &[serde_json::Value],
        source_app: Option<&str>,
    ) -> Vec<serde_json::Value> {
        let locked = !self.places.wm_latest.capture_allowed;
        let mut results = Vec::new();
        let mut scene_needed = false;
        let mut mutated = false;

        for op_val in ops {
            let op = op_val["op"].as_str().unwrap_or("");
            if locked && !matches!(op, "emit_banner" | "emit_alert") {
                results.push(serde_json::json!({
                    "op": op,
                    "ok": false,
                    "error": "blocked during F6 SAS / Ceremony lockdown",
                }));
                continue;
            }
            match op {
                "emit_banner" => {
                    let text = op_val["text"].as_str().unwrap_or("").to_string();
                    self.app_registry.activity_view.banner = text.clone();
                    scene_needed = true;
                    results.push(serde_json::json!({ "op": op, "ok": true, "banner": text }));
                }
                "emit_alert" => {
                    let alert = ActivityAlert {
                        level: op_val["level"].as_str().unwrap_or("info").to_string(),
                        target: op_val["target"].as_str().unwrap_or("").to_string(),
                        message: op_val["message"].as_str().unwrap_or("").to_string(),
                    };
                    self.app_registry.activity_view.alerts.push(alert.clone());
                    scene_needed = true;
                    results.push(serde_json::json!({ "op": op, "ok": true, "alert": alert }));
                }
                "emit_card_view" => {
                    let title = op_val["title"].as_str().unwrap_or("Live Hirsel Applet");
                    let body = op_val["body"].as_str().unwrap_or("");
                    let tone = op_val["tone"].as_str().unwrap_or("sap");
                    let slug: String = title
                        .chars()
                        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
                        .collect::<String>()
                        .trim_matches('-')
                        .to_string();
                    let default_id = if let Some(app) = source_app.filter(|a| !a.starts_with("unit:")) {
                        format!("live-{app}")
                    } else if !slug.is_empty() {
                        format!("live-{slug}")
                    } else {
                        format!("live-{}", source_app.unwrap_or("applet"))
                    };
                    // Reuse existing card (preserving dragged position!) if an applet with the same id or title exists.
                    let existing = self
                        .places
                        .board_latest
                        .cards
                        .iter()
                        .find(|c| c.id == default_id || (c.kind == "applet" && c.title == title))
                        .map(|c| (c.id.clone(), c.x, c.y, c.w, c.h));
                    let (card_id, cx, cy, cw, ch) = match existing {
                        Some((id, x, y, w, h)) => (id, x, y, w, h),
                        None => {
                            let (nx, ny) = self.find_free_card_slot(268, 98);
                            (default_id, nx, ny, 268, 98)
                        }
                    };
                    let res = self.places.board_put_card(&card_id, "applet", tone, cx, cy, cw, ch, title, body).await;
                    results.push(serde_json::json!({ "op": op, "ok": res.is_ok(), "card_id": card_id, "x": cx, "y": cy }));
                }
                "wm_open" => {
                    mutated = true;
                    let app = op_val["app"].as_str().unwrap_or("");
                    results.push(self.apply_wm_open_close(app, "open").await);
                }
                "wm_close" => {
                    mutated = true;
                    let app = op_val["app"].as_str().unwrap_or("");
                    results.push(self.apply_wm_open_close(app, "close").await);
                }
                "wm_toggle" => {
                    mutated = true;
                    let app = op_val["app"].as_str().unwrap_or("");
                    results.push(self.apply_wm_open_close(app, "toggle").await);
                }
                "wm_focus" => {
                    mutated = true;
                    let app = op_val["app"].as_str().unwrap_or("");
                    results.push(self.apply_wm_open_close(app, "focus").await);
                }
                "click" => {
                    mutated = true;
                    let label = op_val["label"].as_str().unwrap_or("").to_ascii_lowercase();
                    let pills = script::top_bar_left_pills();
                    if let Some(p) = pills.iter().find(|p| p.label.to_ascii_lowercase().contains(&label) || p.id.contains(&label)) {
                        let _ = self.places.send_wm(p.action).await;
                        if p.id == "pill-activity" && self.places.wm_latest.layout.activity.is_some() {
                            let _ = self.collect_activity().await;
                        }
                        scene_needed = true;
                        results.push(serde_json::json!({ "op": op, "ok": true, "clicked": p.label }));
                    } else if label.contains("setting") || label == "sys" {
                        self.settings.settings_open_seq = self.settings.settings_open_seq.wrapping_add(1);
                        results.push(serde_json::json!({ "op": op, "ok": true, "clicked": "Settings" }));
                    } else {
                        results.push(serde_json::json!({ "op": op, "ok": false, "error": format!("no element matching `{label}`") }));
                    }
                }
                "activity_sort" => {
                    mutated = true;
                    let by = op_val["by"].as_str().unwrap_or("rss");
                    let ok = self.activity.set_sort(by);
                    scene_needed = true;
                    results.push(serde_json::json!({ "op": op, "ok": ok, "sort_by": self.activity.sort_by }));
                }
                "activity_restart" => {
                    mutated = true;
                    let place = op_val["place"].as_str().unwrap_or("");
                    match self.restart_place(place).await {
                        Ok(v) => results.push(v),
                        Err(e) => results.push(serde_json::json!({ "op": op, "ok": false, "error": format!("{e:#}") })),
                    }
                }
                "shell_def" => {
                    let name = op_val["name"].as_str().unwrap_or("").trim().to_string();
                    let body = op_val["body"].as_str().unwrap_or("").trim().to_string();
                    if !name.is_empty() && !body.is_empty() {
                        self.shell_state.defs.insert(name.clone(), body);
                        self.shell_state.persist();
                        scene_needed = true;
                        results.push(serde_json::json!({ "op": op, "ok": true, "name": name }));
                    } else {
                        results.push(serde_json::json!({ "op": op, "ok": false, "error": "empty def" }));
                    }
                }
                "shell_undef" => {
                    let name = op_val["name"].as_str().unwrap_or("").trim();
                    let removed = self.shell_state.defs.remove(name).is_some();
                    self.shell_state.persist();
                    scene_needed = true;
                    results.push(serde_json::json!({ "op": op, "ok": removed, "name": name }));
                }
                "shell_clear" => {
                    self.shell_state.clear_output();
                    scene_needed = true;
                    results.push(serde_json::json!({ "op": op, "ok": true }));
                }
                "shell_run" => {
                    mutated = true;
                    let cmd = op_val["cmd"].as_str().unwrap_or("").to_string();
                    let r = Box::pin(self.exec_shell_cmd(&cmd)).await;
                    results.push(serde_json::json!({ "op": op, "ok": r.ok, "value": r.value, "table": r.table }));
                }
                "add_card" => {
                    mutated = true;
                    let title = op_val["title"].as_str().unwrap_or("Hirsel Card");
                    let body = op_val["body"].as_str().unwrap_or("");
                    let tone = op_val["tone"].as_str().unwrap_or("cobalt");
                    let id = format!("hirsel-{}", self.places.board_latest.cards.len() + 1);
                    let (nx, ny) = self.find_free_card_slot(248, 98);
                    let res = self.places.board_put_card(&id, "note", tone, nx, ny, 248, 98, title, body).await;
                    results.push(serde_json::json!({ "op": op, "ok": res.is_ok(), "id": id }));
                }
                "delete_card" => {
                    mutated = true;
                    let id = op_val["id"].as_str().unwrap_or("");
                    let res = self.places.board_delete_card(id).await;
                    results.push(serde_json::json!({ "op": op, "ok": res.is_ok(), "id": id }));
                }
                "set_zoom" => {
                    mutated = true;
                    let pct = op_val["pct"].as_u64().unwrap_or(100).clamp(50, 200);
                    let cx = self.places.board_latest.camera.cx;
                    let cy = self.places.board_latest.camera.cy;
                    let res = self.places.board_set_camera(cx, cy, pct).await;
                    results.push(serde_json::json!({ "op": op, "ok": res.is_ok(), "zoom_pct": pct }));
                }
                "set_scale" => {
                    mutated = true;
                    let pct = op_val["pct"].as_u64().unwrap_or(125) as u32;
                    self.apply_ui_scale(pct).await;
                    results.push(serde_json::json!({ "op": op, "ok": true, "ui_scale_pct": self.settings.ui_scale_pct }));
                }
                "set_theme" => {
                    mutated = true;
                    let theme = op_val["theme"].as_str().unwrap_or("darkroom");
                    let ok = self.apply_theme_room(theme).await;
                    results.push(serde_json::json!({ "op": op, "ok": ok, "theme": self.active_theme }));
                }
                "web_navigate" | "web_html" => {
                    mutated = true;
                    let raw_url = if op == "web_html" {
                        format!("data:text/html,{}", op_val["html"].as_str().unwrap_or(""))
                    } else {
                        op_val["url"]
                            .as_str()
                            .unwrap_or("http://127.0.0.1:7712/untrusted")
                            .to_string()
                    };
                    // Host inline `data:text/html,...` or `os.web_html(...)` on the isolated :7712
                    // UntrustedWeb server so `#hex` colors, quotes, and full HTML/JS apps render
                    // reliably in Chromium WebEngine without URL-fragment truncation!
                    let url = if let Some(html_body) = raw_url
                        .strip_prefix("data:text/html;charset=utf-8,")
                        .or_else(|| raw_url.strip_prefix("data:text/html,"))
                    {
                        let slug_src = source_app
                            .map(|s| s.strip_prefix("unit:").unwrap_or(s))
                            .unwrap_or("live");
                        let slug: String = slug_src
                            .chars()
                            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
                            .collect();
                        let slug = if slug.is_empty() { "live".to_string() } else { slug };
                        let doc = if html_body.trim_start().to_ascii_lowercase().starts_with("<!doctype")
                            || html_body.trim_start().to_ascii_lowercase().starts_with("<html")
                        {
                            html_body.to_string()
                        } else {
                            format!("<!doctype html><html><head><meta charset=\"utf-8\"></head>{html_body}</html>")
                        };
                        if let Ok(mut map) = self.web_apps.lock() {
                            map.insert(slug.clone(), doc);
                        }
                        self.web_app_rev = self.web_app_rev.saturating_add(1);
                        format!("http://127.0.0.1:7712/app/{slug}?v={}", self.web_app_rev)
                    } else {
                        raw_url
                    };
                    let new_origin = extract_origin(&url);
                    let origin_changed = new_origin != self.untrusted_origin || self.untrusted_web.is_none();
                    if self.places.wm_latest.layout.web.is_none() {
                        let _ = self.places.send_wm("TOGGLE_WEB").await;
                    }
                    if origin_changed {
                        if let Some(old_web) = self.untrusted_web.take() {
                            self.release_web_viewport(old_web);
                        }
                        self.untrusted_origin = new_origin.clone();
                        let _ = self.launch_web_context("web_untrusted", &url).await;
                    } else if let Some(ref web) = self.untrusted_web {
                        let _ = web._nav.load_url(&url, fweb::LoadUrlParams::default()).await;
                    }
                    scene_needed = true;
                    results.push(serde_json::json!({ "op": op, "ok": true, "url": url, "origin": new_origin }));
                }
                "app_update" => {
                    mutated = true;
                    let app = op_val["app"].as_str().unwrap_or("").to_string();
                    let src = op_val["source"].as_str().unwrap_or("").to_string();
                    let r = Box::pin(self.update_live_app(&app, src, "from hirsel script")).await;
                    results.push(r);
                }
                "app_rollback" => {
                    mutated = true;
                    let app = op_val["app"].as_str().unwrap_or("").to_string();
                    let r = Box::pin(self.rollback_live_app(&app)).await;
                    results.push(r);
                }
                "app_run" => {
                    let app = op_val["app"].as_str().unwrap_or("").to_string();
                    let r = Box::pin(self.run_live_app(&app)).await;
                    results.push(r);
                }
                "ai_complete" => {
                    let tier = op_val["tier"].as_str().unwrap_or("balanced");
                    let prompt = op_val["prompt"].as_str().unwrap_or("");
                    let req = serde_json::json!({
                        "caller": format!("hirsel:{}", source_app.unwrap_or("script")),
                        "tier": tier,
                        "prompt": prompt,
                    })
                    .to_string();
                    let resp = self
                        .acp_broker
                        .complete(&req)
                        .await
                        .unwrap_or_else(|e| serde_json::json!({ "ok": false, "error": format!("{e}") }).to_string());
                    let v: serde_json::Value = serde_json::from_str(&resp).unwrap_or_default();
                    results.push(serde_json::json!({ "op": op, "result": v }));
                }
                "ai_card" => {
                    mutated = true;
                    let tier = op_val["tier"].as_str().unwrap_or("balanced");
                    let title = op_val["title"].as_str().unwrap_or("AI Card");
                    let prompt = op_val["prompt"].as_str().unwrap_or("");
                    let req = serde_json::json!({
                        "caller": format!("hirsel:{}", source_app.unwrap_or("script")),
                        "tier": tier,
                        "prompt": prompt,
                    })
                    .to_string();
                    let resp = self
                        .acp_broker
                        .complete(&req)
                        .await
                        .unwrap_or_else(|e| serde_json::json!({ "ok": false, "error": format!("{e}") }).to_string());
                    let v: serde_json::Value = serde_json::from_str(&resp).unwrap_or_default();
                    let body = v["text"]
                        .as_str()
                        .or_else(|| v["hint"].as_str())
                        .or_else(|| v["error"].as_str())
                        .unwrap_or("no response");
                    let id = format!("ai-{}", self.places.board_latest.cards.len() + 1);
                    let (nx, ny) = self.find_free_card_slot(268, 110);
                    let _ = self.places.board_put_card(&id, "applet", "violet", nx, ny, 268, 110, title, body).await;
                    results.push(serde_json::json!({ "op": op, "ok": v["ok"], "id": id, "provider": v["provider"] }));
                }
                "acp_boot" => {
                    mutated = true;
                    let prov = op_val["provider"].as_str().unwrap_or("claude-code");
                    let raw = self.acp_bus.control("vm_boot", prov).await.unwrap_or_default();
                    let v: serde_json::Value = serde_json::from_str(&raw).unwrap_or_default();
                    results.push(serde_json::json!({ "op": op, "result": v }));
                }
                "acp_stop" => {
                    mutated = true;
                    let prov = op_val["provider"].as_str().unwrap_or("claude-code");
                    let raw = self.acp_bus.control("vm_stop", prov).await.unwrap_or_default();
                    let v: serde_json::Value = serde_json::from_str(&raw).unwrap_or_default();
                    results.push(serde_json::json!({ "op": op, "result": v }));
                }
                "instance_spawn" => {
                    mutated = true;
                    let unit = op_val["unit"].as_str().unwrap_or("");
                    let args = op_val["args"].as_str().unwrap_or("");
                    let target = instances::RenderTarget::parse(
                        op_val["target"].as_str().unwrap_or("flatland"),
                    )
                    .unwrap_or(instances::RenderTarget::Flatland);
                    let res = Box::pin(self.spawn_instance(unit, args, target)).await;
                    results.push(serde_json::json!({ "op": op, "result": res }));
                }
                "instance_event" => {
                    mutated = true;
                    let id = op_val["id"].as_str().unwrap_or("");
                    let ev = op_val["event"].as_str().unwrap_or("");
                    let val = op_val["value"].as_str().unwrap_or("");
                    let res = Box::pin(self.dispatch_instance_event(id, ev, "", val)).await;
                    results.push(serde_json::json!({ "op": op, "result": res }));
                }
                "instance_move" => {
                    mutated = true;
                    let id = op_val["id"].as_str().unwrap_or("");
                    let target = instances::RenderTarget::parse(
                        op_val["target"].as_str().unwrap_or("flatland"),
                    )
                    .unwrap_or(instances::RenderTarget::Flatland);
                    let res = Box::pin(self.move_instance(id, target)).await;
                    results.push(serde_json::json!({ "op": op, "result": res }));
                }
                "instance_close" => {
                    mutated = true;
                    let id = op_val["id"].as_str().unwrap_or("");
                    let res = Box::pin(self.close_instance(id)).await;
                    results.push(serde_json::json!({ "op": op, "result": res }));
                }
                other => {
                    results.push(serde_json::json!({ "op": other, "ok": false, "error": "unknown os@1 op" }));
                }
            }
        }

        if mutated {
            let names: Vec<&str> = ops.iter().filter_map(|v| v["op"].as_str()).collect();
            self.audit_log.push(format!("hirsel-eval ops: {}", names.join(", ")));
            self.persist_state();
        }
        if scene_needed {
            let _ = self.apply_scene().await;
        }
        results
    }

    async fn run_hirsel(
        &mut self,
        source: &str,
        check_only: bool,
        source_app: Option<&str>,
    ) -> serde_json::Value {
        let _ = self.collect_activity().await;
        let (_tree, stdin) = self.build_tree_and_stdin();
        let Some(ref mut ev) = self.eval_client else {
            return serde_json::json!({
                "ok": false,
                "diagnostics": ["hirsel-eval runtime is not running"],
            });
        };
        let eval_res = if check_only {
            ev.check(source).await
        } else {
            ev.eval(source, &stdin, 16 * 1024 * 1024).await
        };
        match eval_res {
            Ok(res) => {
                let op_results = if res.ok && !check_only && !res.ops.is_empty() {
                    self.apply_hirsel_ops(&res.ops, source_app).await
                } else {
                    Vec::new()
                };
                serde_json::json!({
                    "ok": res.ok,
                    "diagnostics": res.diagnostics,
                    "logs": res.logs,
                    "ops_emitted": res.ops.len(),
                    "op_results": op_results,
                    "used_bytes": res.used_bytes,
                    "compile_ms": res.compile_ms,
                    "run_ms": res.run_ms,
                })
            }
            Err(e) => serde_json::json!({
                "ok": false,
                "diagnostics": [format!("hirsel-eval IPC error: {e:#}")],
            }),
        }
    }

    async fn run_live_app(&mut self, name: &str) -> serde_json::Value {
        let Some(rec) = self.app_registry.get(name).cloned() else {
            return serde_json::json!({ "ok": false, "error": format!("app `{name}` not found") });
        };
        if !rec.editable {
            return serde_json::json!({
                "ok": false,
                "error": format!("`{name}` is a compiled system module (read-only source inspection)")
            });
        }
        if name == "activity" {
            self.app_registry.activity_view.alerts.clear();
        }
        let res = self.run_hirsel(&rec.source, false, Some(name)).await;
        let ok = res["ok"].as_bool().unwrap_or(false);
        if name == "activity" && ok {
            self.app_registry.activity_view.last_compile_ms = res["compile_ms"].as_u64().unwrap_or(0);
            self.app_registry.activity_view.last_run_ms = res["run_ms"].as_u64().unwrap_or(0);
        }
        if let Some(entry) = self.app_registry.apps.get_mut(name) {
            entry.last_logs = res["logs"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            entry.last_error = if ok {
                None
            } else {
                Some(
                    res["diagnostics"]
                        .as_array()
                        .map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join("; "))
                        .unwrap_or_else(|| "eval failed".to_string()),
                )
            };
        }
        if self.activity_attached && name == "activity" {
            let _ = self.apply_scene().await;
        }
        res
    }

    async fn update_live_app(&mut self, name: &str, new_source: String, note: &str) -> serde_json::Value {
        if !self.places.wm_latest.capture_allowed {
            return serde_json::json!({
                "ok": false,
                "error": "live code updates are blocked during F6 SAS / Ceremony lockdown",
            });
        }
        if !self.app_registry.is_editable(name) {
            return serde_json::json!({
                "ok": false,
                "error": format!("`{name}` is a protected verified system module (read-only)"),
            });
        }
        // Step 1: Transactional type-check & ownership-check BEFORE touching the running app!
        let chk = self.run_hirsel(&new_source, true, Some(name)).await;
        if chk["ok"].as_bool() != Some(true) {
            return serde_json::json!({
                "ok": false,
                "stage": "typecheck",
                "diagnostics": chk["diagnostics"],
                "compile_ms": chk["compile_ms"],
                "note": "Running app was NOT modified because Hirsel type-checking refused the edit.",
            });
        }
        // Step 2: Persist new Fxfs revision and swap live source
        match self.app_registry.commit_update(name, new_source, note) {
            Ok(rec) => {
                self.audit_log.push(format!("app HOT-SWAP {name} -> rev {} ({note})", rec.rev));
                self.persist_state();
                let run_res = self.run_live_app(name).await;
                serde_json::json!({
                    "ok": true,
                    "name": rec.name,
                    "rev": rec.rev,
                    "revisions": rec.revisions.len(),
                    "run": run_res,
                })
            }
            Err(e) => serde_json::json!({ "ok": false, "error": e }),
        }
    }

    async fn rollback_live_app(&mut self, name: &str) -> serde_json::Value {
        if !self.places.wm_latest.capture_allowed {
            return serde_json::json!({ "ok": false, "error": "blocked during SAS lockdown" });
        }
        match self.app_registry.rollback(name) {
            Ok(rec) => {
                self.audit_log.push(format!("app ROLLBACK {name} -> rev {}", rec.rev));
                self.persist_state();
                let run_res = self.run_live_app(name).await;
                serde_json::json!({
                    "ok": true,
                    "name": rec.name,
                    "rev": rec.rev,
                    "run": run_res,
                })
            }
            Err(e) => serde_json::json!({ "ok": false, "error": e }),
        }
    }

    async fn handle_mcp_rpc(&mut self, request_json: &str) -> serde_json::Value {
        let req: serde_json::Value = match serde_json::from_str(request_json) {
            Ok(v) => v,
            Err(e) => {
                return serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": serde_json::Value::Null,
                    "error": { "code": -32700, "message": format!("Parse error: {e}") }
                });
            }
        };
        let id = req.get("id").cloned().unwrap_or(serde_json::Value::Null);
        let method = req["method"].as_str().unwrap_or("");
        let params = req.get("params").cloned().unwrap_or_else(|| serde_json::json!({}));

        let res: std::result::Result<serde_json::Value, (i64, String)> = match method {
            "initialize" => Ok(serde_json::json!({
                "protocolVersion": "2025-03-26",
                "serverInfo": { "name": "hirsel-os-mcp", "version": "0.2.0" },
                "capabilities": {
                    "tools": { "listChanged": false },
                    "resources": { "listChanged": false }
                }
            })),
            "notifications/initialized" | "ping" => Ok(serde_json::json!({})),
            "tools/list" => Ok(serde_json::json!({ "tools": acp_bridge::mcp_tools_schema() })),
            "resources/list" => Ok(serde_json::json!({ "resources": acp_bridge::mcp_resources_schema() })),
            "resources/read" => {
                let uri = params["uri"].as_str().unwrap_or("");
                if !self.places.wm_latest.capture_allowed {
                    Err((-32003, "REDACTED_SAS_LOCKED: capture locked during F6 SAS / Ceremony".into()))
                } else {
                    let payload = match uri {
                        "hirsel://tree" => {
                            let _ = self.collect_activity().await;
                            let (tree, _) = self.build_tree_and_stdin();
                            tree
                        }
                        "hirsel://activity" => {
                            let snap = self.collect_activity().await;
                            serde_json::to_value(&snap).unwrap_or_default()
                        }
                        "hirsel://apps" => serde_json::json!({ "apps": self.app_registry.summary_list() }),
                        "hirsel://acp/providers" => {
                            let raw = self.acp_bus.list_providers().await.unwrap_or_default();
                            serde_json::from_str(&raw).unwrap_or_default()
                        }
                        _ => return serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32004, "message": format!("unknown resource '{uri}'") }
                        }),
                    };
                    Ok(serde_json::json!({
                        "contents": [{
                            "uri": uri,
                            "mimeType": "application/json",
                            "text": payload.to_string(),
                        }]
                    }))
                }
            }
            "tools/call" => {
                let name = params["name"].as_str().unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or_else(|| serde_json::json!({}));
                let locked = !self.places.wm_latest.capture_allowed;
                let revoked = !self.places.wm_latest.agent_conn;
                if revoked {
                    Err((-32003, "CARETAKER_REVOKED: F8 kill switch active".into()))
                } else if locked {
                    Err((-32003, "REDACTED_SAS_LOCKED: tool access suspended during F6 SAS / Ceremony".into()))
                } else {
                    let approval_mode = self
                        .acp_cache["approval_mode"]
                        .as_str()
                        .unwrap_or("auto-apps")
                        .to_string();
                    let is_mutation = matches!(
                        name,
                        "os_app_hotswap" | "os_app_rollback" | "os_eval_hirsel" | "os_shell_exec" | "os_wm_action"
                    );
                    if is_mutation && approval_mode == "read-only" {
                        Err((-32003, format!("ACP approval_mode is 'read-only'; mutation tool '{name}' denied")))
                    } else if is_mutation && approval_mode == "supervised" && name != "os_eval_hirsel" {
                        let summary = format!("MCP_{name}");
                        let _ = self
                            .places
                            .send_wm(&format!("STAGE {} 42 0 hirsel-os {summary}", self.next_effect_id))
                            .await;
                        self.next_effect_id += 1;
                        let _ = self.apply_scene().await;
                        Ok(serde_json::json!({
                            "content": [{
                                "type": "text",
                                "text": serde_json::json!({
                                    "staged": true,
                                    "approval_mode": "supervised",
                                    "tool": name,
                                    "note": "Staged in hirsel-wm Powerbox Outbox modal for human approval."
                                }).to_string()
                            }]
                        }))
                    } else {
                        let tool_out = match name {
                            "os_tree" => {
                                let _ = self.collect_activity().await;
                                let (tree, _) = self.build_tree_and_stdin();
                                tree
                            }
                            "os_activity" => {
                                let snap = self.collect_activity().await;
                                serde_json::to_value(&snap).unwrap_or_default()
                            }
                            "os_app_list" => serde_json::json!({ "apps": self.app_registry.summary_list() }),
                            "os_app_source" => {
                                let app = args["name"].as_str().unwrap_or("activity");
                                match self.app_registry.get(app) {
                                    Some(rec) => serde_json::to_value(rec).unwrap_or_default(),
                                    None => serde_json::json!({ "ok": false, "error": format!("app '{app}' not found") }),
                                }
                            }
                            "os_app_hotswap" => {
                                let app = args["name"].as_str().unwrap_or("");
                                let src = args["source"].as_str().unwrap_or("").to_string();
                                let note = args["note"].as_str().unwrap_or("mcp hotswap");
                                self.update_live_app(app, src, note).await
                            }
                            "os_app_rollback" => {
                                let app = args["name"].as_str().unwrap_or("");
                                self.rollback_live_app(app).await
                            }
                            "os_eval_hirsel" => {
                                let src = args["source"].as_str().unwrap_or("");
                                let chk = args["check_only"].as_bool().unwrap_or(false);
                                self.run_hirsel(src, chk, None).await
                            }
                            "os_shell_exec" => {
                                let cmd = args["cmd"].as_str().unwrap_or("");
                                let r = self.exec_shell_cmd(cmd).await;
                                serde_json::to_value(&r).unwrap_or_default()
                            }
                            "os_wm_action" => {
                                if let Some(th) = args["theme"].as_str() {
                                    let ok = self.apply_theme_room(th).await;
                                    serde_json::json!({ "ok": ok, "theme": self.active_theme })
                                } else if let Some(sc) = args["ui_scale_pct"].as_u64() {
                                    self.apply_ui_scale(sc as u32).await;
                                    serde_json::json!({ "ok": true, "ui_scale_pct": self.settings.ui_scale_pct })
                                } else {
                                    let cmd = args["cmd"].as_str().unwrap_or("");
                                    match self.places.send_wm(cmd).await {
                                        Ok(st) => {
                                            let _ = self.apply_scene().await;
                                            serde_json::to_value(&st).unwrap_or_default()
                                        }
                                        Err(e) => serde_json::json!({ "ok": false, "error": format!("{e:#}") }),
                                    }
                                }
                            }
                            "os_ai_complete" => {
                                let req_j = serde_json::json!({
                                    "caller": "mcp:os_ai_complete",
                                    "tier": args["tier"].as_str().unwrap_or("balanced"),
                                    "provider": args["provider"],
                                    "prompt": args["prompt"].as_str().unwrap_or(""),
                                    "system": args["system"].as_str().unwrap_or(""),
                                })
                                .to_string();
                                let raw = self.acp_broker.complete(&req_j).await.unwrap_or_default();
                                serde_json::from_str(&raw).unwrap_or_default()
                            }
                            "os_unit_list" => {
                                serde_json::json!({ "units": self.repl.summary_rows() })
                            }
                            "os_unit_compile" => {
                                let uname = args["name"].as_str().unwrap_or("");
                                let usrc = args["source"].as_str().unwrap_or("");
                                self.compile_hirsel_unit(uname, usrc).await
                            }
                            "os_unit_run" => {
                                let uname = args["name"].as_str().unwrap_or("");
                                let uargs: Vec<String> = args["args"]
                                    .as_array()
                                    .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
                                    .unwrap_or_default();
                                self.run_hirsel_unit(uname, &uargs).await
                            }
                            "os_instance_list" => self.instances.to_json_list(),
                            "os_instance_spawn" => {
                                let unit = args["unit"].as_str().unwrap_or("");
                                let uargs = args["args"].as_str().unwrap_or("");
                                let target = instances::RenderTarget::parse(
                                    args["target"].as_str().unwrap_or("flatland"),
                                )
                                .unwrap_or(instances::RenderTarget::Flatland);
                                self.spawn_instance(unit, uargs, target).await
                            }
                            "os_instance_event" => {
                                let iid = args["id"].as_str().unwrap_or("");
                                let ev = args["event"].as_str().unwrap_or("");
                                let fld = args["field"].as_str().unwrap_or("");
                                let val = args["value"].as_str().unwrap_or("");
                                self.dispatch_instance_event(iid, ev, fld, val).await
                            }
                            "os_instance_close" => {
                                let iid = args["id"].as_str().unwrap_or("");
                                self.close_instance(iid).await
                            }
                            "os_which" => {
                                let q = args["name"].as_str().unwrap_or("");
                                self.which_command(q)
                            }
                            other => serde_json::json!({ "ok": false, "error": format!("unknown MCP tool '{other}'") }),
                        };
                        Ok(serde_json::json!({
                            "content": [{ "type": "text", "text": tool_out.to_string() }]
                        }))
                    }
                }
            }
            other => Err((-32601, format!("MCP method '{other}' not found"))),
        };

        match res {
            Ok(v) => serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": v }),
            Err((code, message)) => serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": code, "message": message }
            }),
        }
    }

    fn build_stdin_with_args(&self, args: &[String]) -> String {
        let (_, base_stdin) = self.build_tree_and_stdin();
        let mut hdr = String::new();
        hdr.push_str(&format!("args={}\n", args.join(" ")));
        hdr.push_str(&format!("argc={}\n", args.len()));
        for (i, a) in args.iter().enumerate() {
            hdr.push_str(&format!("arg{i}={}\n", a.replace('\n', " ")));
        }
        hdr.push_str(&base_stdin);
        hdr
    }

    async fn verify_wm_unit_invariants(&mut self) -> Result<()> {
        let ev = self
            .eval_client
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("hirsel-eval unavailable"))?;

        // Dry-run #1: Multi-window normal layout (Shell + 2 dynamic Flatland panes)
        let test_panes = vec!["counter#1".to_string(), "browser#1".to_string()];
        let stdin_normal = instances::build_wm_stdin(
            1280,
            800,
            TOP_BAR_H,
            50,
            50,
            "figments",
            false,
            "darkroom",
            true,
            false,
            false,
            &test_panes,
        );
        let r1 = ev.run_unit("wm", &stdin_normal, 8 * 1024 * 1024).await?;
        if !r1.ok {
            anyhow::bail!("wm dry-run failed: {}", r1.diagnostics.join("; "));
        }
        let j1 = r1
            .json_out
            .ok_or_else(|| anyhow::anyhow!("wm dry-run emitted no @HIRSEL_JSON layout"))?;
        let plan1 = instances::WmLayoutPlan::from_json(&j1)?;
        plan1.validate_normal(1280, 800, TOP_BAR_H as i32, &["counter#1", "browser#1"])?;

        // Dry-run #2: SAS lockdown security invariant (`capture_allowed == false`, `focused == "trusted_chrome"`)
        let stdin_sas = instances::build_wm_stdin(
            1280,
            800,
            TOP_BAR_H,
            50,
            50,
            "figments",
            true,
            "darkroom",
            true,
            false,
            false,
            &[],
        );
        let r2 = ev.run_unit("wm", &stdin_sas, 8 * 1024 * 1024).await?;
        if !r2.ok {
            anyhow::bail!("wm SAS dry-run failed: {}", r2.diagnostics.join("; "));
        }
        let j2 = r2
            .json_out
            .ok_or_else(|| anyhow::anyhow!("wm SAS dry-run emitted no @HIRSEL_JSON layout"))?;
        let plan2 = instances::WmLayoutPlan::from_json(&j2)?;
        plan2.validate_sas_locked()?;
        Ok(())
    }

    async fn compile_hirsel_unit(&mut self, name: &str, source: &str) -> serde_json::Value {
        if !self.places.wm_latest.capture_allowed {
            return serde_json::json!({ "ok": false, "error": "blocked during SAS lockdown" });
        }
        let name = name.trim();
        if !HirselReplState::is_valid_unit_name(name) {
            return serde_json::json!({
                "ok": false,
                "error": format!("invalid unit name `{name}` (start with letter, use [a-zA-Z0-9_-])")
            });
        }
        let Some(ev) = self.eval_client.as_mut() else {
            return serde_json::json!({ "ok": false, "error": "hirsel-eval unavailable" });
        };
        let compiled = ev.compile_unit(name, source).await;
        match compiled {
            Ok(res) if res.ok => {
                // Non-brickable invariant guard for live-editable `wm` unit!
                if name == "wm" {
                    if let Err(guard_err) = self.verify_wm_unit_invariants().await {
                        // Roll back `wm` in `hirsel-eval` to last known-good source immediately!
                        let rollback_src = self.wm_last_good_source.clone();
                        if let Some(ev2) = self.eval_client.as_mut() {
                            let _ = ev2.compile_unit("wm", &rollback_src).await;
                        }
                        self.audit_log.push(format!("wm GUARD REJECTED: {guard_err:#}"));
                        return serde_json::json!({
                            "ok": false,
                            "guard_rejected": true,
                            "error": format!("wm invariant guard rejected update: {guard_err:#}"),
                            "compile_ms": res.compile_ms,
                        });
                    }
                    self.wm_last_good_source = source.to_string();
                    self.wm_custom_active = source.trim() != instances::BUILTIN_WM_HIRSEL.trim();
                }

                let rec = self.repl.record_compiled_unit(
                    name,
                    source.to_string(),
                    res.unit_meta.as_ref(),
                );
                self.shell_state.units_count = self.repl.units.len();
                self.audit_log.push(format!(
                    "unit COMPILE {name} rev {} ({} IR fns, {}ms)",
                    rec.rev, rec.functions, rec.compile_ms
                ));

                // Live hot-reload: if `wm` updated, re-tile desktop immediately;
                // if a UI unit updated, refresh all running instances preserving their persisted state!
                if name == "wm" {
                    let _ = self.apply_scene().await;
                } else {
                    let inst_ids = self.instances.ids_for_unit(name);
                    for id in inst_ids {
                        let _ = self.dispatch_instance_event(&id, "hot_reload", "", "").await;
                    }
                }

                serde_json::json!({
                    "ok": true,
                    "unit": rec,
                    "logs": res.logs,
                    "compile_ms": res.compile_ms,
                    "wm_verified": name == "wm",
                })
            }
            Ok(res) => serde_json::json!({
                "ok": false,
                "diagnostics": res.diagnostics,
                "compile_ms": res.compile_ms,
            }),
            Err(e) => serde_json::json!({ "ok": false, "error": format!("{e:#}") }),
        }
    }

    async fn run_hirsel_unit(&mut self, name: &str, args: &[String]) -> serde_json::Value {
        let name = name.trim();
        let _ = self.collect_activity().await;
        let stdin = self.build_stdin_with_args(args);
        let res = match self.eval_client.as_mut() {
            Some(ev) => match ev.run_unit(name, &stdin, 16 * 1024 * 1024).await {
                Ok(r) => r,
                Err(e) => return serde_json::json!({ "ok": false, "error": format!("{e:#}") }),
            },
            None => return serde_json::json!({ "ok": false, "error": "hirsel-eval unavailable" }),
        };
        if let Some(u) = self.repl.units.get_mut(name) {
            u.runs += 1;
        }
        let op_results = if res.ok && !res.ops.is_empty() {
            self.apply_hirsel_ops(&res.ops, Some(name)).await
        } else {
            Vec::new()
        };
        serde_json::json!({
            "ok": res.ok,
            "unit": name,
            "args": args,
            "diagnostics": res.diagnostics,
            "logs": res.logs,
            "json_out": res.json_out,
            "ops_emitted": res.ops.len(),
            "op_results": op_results,
            "used_bytes": res.used_bytes,
            "compile_ms": res.compile_ms,
            "run_ms": res.run_ms,
        })
    }

    async fn drop_hirsel_unit(&mut self, name: &str) -> serde_json::Value {
        let name = name.trim();
        if let Some(ev) = self.eval_client.as_mut() {
            let _ = ev.drop_unit(name).await;
        }
        let removed = self.repl.remove_unit(name);
        self.shell_state.units_count = self.repl.units.len();
        serde_json::json!({ "ok": removed, "dropped": name })
    }

    fn which_command(&self, raw_name: &str) -> serde_json::Value {
        let name = raw_name.trim();
        if name.is_empty() {
            return serde_json::json!({ "ok": false, "error": "usage: which <command>" });
        }
        let mut hits: Vec<serde_json::Value> = Vec::new();
        if let Some(body) = self.shell_state.defs.get(name) {
            hits.push(serde_json::json!({
                "kind": "alias",
                "source": "/data/shell.json",
                "detail": body,
            }));
        }
        if shell::is_shell_builtin_name(name) {
            hits.push(serde_json::json!({
                "kind": "builtin",
                "source": "hirsel_session/src/shell.rs",
                "detail": "built-in hirsel-sh command",
            }));
        }
        if let Some(u) = self.repl.units.get(name) {
            let is_sys = instances::BUILTIN_SYSTEM_UNITS.iter().any(|(n, _)| *n == name);
            hits.push(serde_json::json!({
                "kind": if is_sys { "system-unit" } else { "unit" },
                "source": format!("/data/units/{name}.hirsel"),
                "detail": format!("CoreIR rev {} ({} fns, {} runs)", u.rev, u.functions, u.runs),
            }));
        }
        if let Some(app) = self.app_registry.get(name) {
            hits.push(serde_json::json!({
                "kind": "live-app",
                "source": format!("/data/apps/{name}.hirsel"),
                "detail": format!("{} (rev {}, editable={})", app.title, app.rev, app.editable),
            }));
        }
        if hits.is_empty() {
            return serde_json::json!({
                "ok": false,
                "name": name,
                "found": false,
                "error": format!("`{name}` not found in aliases, builtins, /data/units, or /data/apps"),
            });
        }
        let active = hits.remove(0);
        serde_json::json!({
            "ok": true,
            "name": name,
            "found": true,
            "kind": active["kind"],
            "source": active["source"],
            "detail": active["detail"],
            "shadowed": hits,
        })
    }

    async fn spawn_instance(
        &mut self,
        unit: &str,
        args: &str,
        target: instances::RenderTarget,
    ) -> serde_json::Value {
        self.spawn_instance_with_opts(unit, args, target, false, None).await
    }

    async fn spawn_instance_with_opts(
        &mut self,
        unit: &str,
        args: &str,
        target: instances::RenderTarget,
        floating: bool,
        ws_opt: Option<u64>,
    ) -> serde_json::Value {
        let unit = unit.trim();
        if unit.is_empty() {
            return serde_json::json!({ "ok": false, "error": "usage: spawn <unit> [args...] [--in flatland|figments] [--float] [--ws 1..4]" });
        }
        if !self.repl.units.contains_key(unit) {
            return serde_json::json!({
                "ok": false,
                "error": format!("unit `{unit}` not compiled (run `units` to list available units)")
            });
        }
        if target == instances::RenderTarget::Figments && unit == "browser" {
            return serde_json::json!({
                "ok": false,
                "error": "browser-surface units cannot dock inside Figments DOM; spawn in `--in flatland` (optionally `--float`)"
            });
        }
        let id = self.instances.spawn(unit, args, target);
        let ws = ws_opt.unwrap_or(self.places.wm_latest.active_ws).clamp(1, 4);
        if let Some(inst) = self.instances.get_mut(&id) {
            inst.wm_floating = floating;
            inst.workspace = ws;
        }
        let _ = self.instances.save();
        self.audit_log.push(format!(
            "instance SPAWN {id} (unit={unit}, target={}, float={floating}, ws={ws})",
            target.as_str()
        ));
        let res = self.dispatch_instance_event(&id, "init", "", "").await;
        // Enforce surface isolation even for custom user units that emit `ui.surface(...)`
        if target == instances::RenderTarget::Figments
            && self
                .instances
                .get(&id)
                .and_then(|i| i.ui_tree.as_ref())
                .map(instances::ui_tree_contains_surface)
                .unwrap_or(false)
        {
            let _ = self.instances.close(&id);
            return serde_json::json!({
                "ok": false,
                "error": "units containing embedded browser surfaces must run in native Flatland, not Figments DOM"
            });
        }
        if target == instances::RenderTarget::Flatland {
            let placement = if floating { "floating" } else { "tiled" };
            let domain = if unit == "browser" { "browser_pane" } else { "native_unit" };
            let (ix, iy, iw, ih) = self
                .instances
                .get(&id)
                .map(|i| (i.x.max(0), i.y.max(TOP_BAR_H as i32), i.w.max(360), i.h.max(260)))
                .unwrap_or((120, 96, 460, 320));
            let _ = self.places.send_wm2(&["WIN_ADD", &id, domain, placement]).await;
            if ws != self.places.wm_latest.active_ws {
                let ws_s = ws.to_string();
                let _ = self.places.send_wm2(&["WS_MOVE", &ws_s, &id]).await;
            }
            if floating {
                let (xs, ys, ws_px, hs_px) =
                    (ix.to_string(), iy.to_string(), iw.to_string(), ih.to_string());
                let _ = self
                    .places
                    .send_wm2(&["FLOAT_SET", &id, &xs, &ys, &ws_px, &hs_px])
                    .await;
            }
            self.focused_instance = Some(id.clone());
            let _ = self.apply_scene().await;
        }
        res
    }

    async fn dispatch_instance_event(
        &mut self,
        id: &str,
        event: &str,
        field: &str,
        value: &str,
    ) -> serde_json::Value {
        let Some(inst) = self.instances.get(id).cloned() else {
            return serde_json::json!({ "ok": false, "error": format!("instance `{id}` not found") });
        };
        let _ = self.collect_activity().await;
        let (_, base_stdin) = self.build_tree_and_stdin();
        let stdin = instances::build_instance_stdin(
            &base_stdin,
            &inst,
            event,
            field,
            value,
            inst.w,
            inst.h,
        );
        let res = match self.eval_client.as_mut() {
            Some(ev) => match ev.run_unit(&inst.unit, &stdin, 16 * 1024 * 1024).await {
                Ok(r) => r,
                Err(e) => return serde_json::json!({ "ok": false, "error": format!("{e:#}") }),
            },
            None => return serde_json::json!({ "ok": false, "error": "hirsel-eval unavailable" }),
        };
        if !res.ok {
            return serde_json::json!({
                "ok": false,
                "id": id,
                "unit": inst.unit,
                "diagnostics": res.diagnostics,
            });
        }
        self.instances
            .apply_eval_output(id, res.ui_tree.clone(), &res.state_updates);
        if !res.ops.is_empty() {
            let _ = self.apply_hirsel_ops(&res.ops, Some(&inst.unit)).await;
        }
        if inst.target == instances::RenderTarget::Flatland {
            let _ = self.apply_scene().await;
        }
        let updated = self.instances.get(id).cloned();
        serde_json::json!({
            "ok": true,
            "id": id,
            "unit": inst.unit,
            "target": inst.target.as_str(),
            "event": event,
            "state": updated.as_ref().map(|u| serde_json::Value::Object(u.state.clone())).unwrap_or(serde_json::json!({})),
            "ui_tree": updated.as_ref().and_then(|u| u.ui_tree.clone()),
            "rev": updated.as_ref().map(|u| u.rev).unwrap_or(0),
            "compile_ms": res.compile_ms,
            "run_ms": res.run_ms,
        })
    }

    async fn move_instance(
        &mut self,
        id: &str,
        target: instances::RenderTarget,
    ) -> serde_json::Value {
        let Some(existing) = self.instances.get(id).cloned() else {
            return serde_json::json!({ "ok": false, "error": format!("instance `{id}` not found") });
        };
        if target == instances::RenderTarget::Figments {
            let has_surface = existing.unit == "browser"
                || existing
                    .ui_tree
                    .as_ref()
                    .map(instances::ui_tree_contains_surface)
                    .unwrap_or(false);
            if has_surface {
                return serde_json::json!({
                    "ok": false,
                    "error": format!("cannot dock `{id}` into Figments DOM: browser-surface units must remain in native Flatland")
                });
            }
        }
        if !self.instances.move_target(id, target) {
            return serde_json::json!({ "ok": false, "error": format!("instance `{id}` not found") });
        }
        if target == instances::RenderTarget::Figments {
            if self.focused_instance.as_deref() == Some(id) {
                self.focused_instance = None;
            }
            let _ = self.places.send_wm2(&["WIN_REMOVE", id]).await;
            self.destroy_instance_resources(id);
        } else {
            // Pop-out from Figments canvas -> floating native Flatland window on the active workspace!
            let ws = self.places.wm_latest.active_ws.clamp(1, 4);
            let domain = if existing.unit == "browser" { "browser_pane" } else { "native_unit" };
            if let Some(inst) = self.instances.get_mut(id) {
                inst.wm_floating = true;
                inst.workspace = ws;
            }
            let _ = self.instances.save();
            let ix = existing.x.max(40).to_string();
            let iy = existing.y.max(TOP_BAR_H as i32 + 24).to_string();
            let iw = existing.w.max(380).to_string();
            let ih = existing.h.max(280).to_string();
            let _ = self.places.send_wm2(&["WIN_ADD", id, domain, "floating"]).await;
            let _ = self.places.send_wm2(&["FLOAT_SET", id, &ix, &iy, &iw, &ih]).await;
            self.focused_instance = Some(id.to_string());
        }
        self.audit_log.push(format!("instance MOVE {id} -> {}", target.as_str()));
        let res = self.dispatch_instance_event(id, "renderer_changed", "", target.as_str()).await;
        let _ = self.apply_scene().await;
        res
    }

    async fn close_instance(&mut self, id: &str) -> serde_json::Value {
        let Some(removed) = self.instances.close(id) else {
            return serde_json::json!({ "ok": false, "error": format!("instance `{id}` not found") });
        };
        if self.focused_instance.as_deref() == Some(id) {
            self.focused_instance = None;
        }
        if self.pointer_op.target_win_id() == Some(id) {
            self.pointer_op = wm_input::PointerOp::Default;
        }
        let _ = self.places.send_wm2(&["WIN_REMOVE", id]).await;
        self.destroy_instance_resources(id);
        self.audit_log.push(format!("instance CLOSE {id} (unit={})", removed.unit));
        let _ = self.apply_scene().await;
        serde_json::json!({ "ok": true, "closed": id, "unit": removed.unit })
    }

    fn wm_status_json(&self) -> serde_json::Value {
        let wm_rec = self.repl.units.get("wm");
        let plan = &self.places.wm_latest;
        let panes: Vec<serde_json::Value> = if self.wm_custom_active {
            self.wm_last_layout
                .as_ref()
                .map(|l| {
                    l.panes
                        .iter()
                        .map(|(id, r)| serde_json::json!({ "id": id, "x": r.x, "y": r.y, "w": r.w, "h": r.h }))
                        .collect()
                })
                .unwrap_or_default()
        } else {
            let flatland_ids = self.instances.flatland_ids();
            flatland_ids
                .iter()
                .map(|id| {
                    if let Some(pw) = plan.windows.iter().find(|w| w.id == *id) {
                        serde_json::json!({
                            "id": pw.id,
                            "ws": pw.ws,
                            "placement": pw.placement,
                            "layer": pw.layer,
                            "visible": pw.visible,
                            "x": pw.x,
                            "y": pw.y,
                            "w": pw.w,
                            "h": pw.h,
                        })
                    } else {
                        serde_json::json!({ "id": id, "visible": false, "x": 0, "y": 0, "w": 0, "h": 0 })
                    }
                })
                .collect()
        };
        serde_json::json!({
            "unit": "wm",
            "source_path": "/data/units/wm.hirsel",
            "rev": wm_rec.map(|r| r.rev).unwrap_or(0),
            "functions": wm_rec.map(|r| r.functions).unwrap_or(0),
            "custom_wm_active": self.wm_custom_active,
            "top_badge": self.wm_last_layout.as_ref().map(|l| l.top_badge.as_str()).unwrap_or("wm@hirsel"),
            "screen": format!("{}x{}", plan.w, plan.h),
            "active_ws": plan.active_ws,
            "fullscreen": plan.fullscreen,
            "scratchpad_count": plan.scratchpad_count,
            "scratchpad_visible": plan.scratchpad_visible,
            "split_x_pct": plan.split_x_pct,
            "split_y_pct": plan.split_y_pct,
            "focused": plan.focused,
            "sas": plan.sas,
            "capture_allowed": plan.capture_allowed,
            "workspaces": plan.workspaces,
            "windows": plan.windows,
            "tab_bars": plan.tab_bars,
            "flatland_panes": panes,
            "hint": "Commands: wm [nodes|workspaces|ws <1..4>|move-ws <1..4>|focus <dir|id>|swap <dir|master>|col <left|right|tabbed|ratio N>|float [id]|fullscreen [id]|scratch [send|toggle]|preset <studio|two_col|three_col|monocle|reset>|split <left|right|up|down|reset>]",
        })
    }

    async fn exec_wm_subcommand(&mut self, args: &[String]) -> (bool, serde_json::Value) {
        if args.is_empty() {
            return (true, self.wm_status_json());
        }
        let sub = args[0].to_ascii_lowercase();
        let a1 = args.get(1).map(|s| s.as_str()).unwrap_or("");
        let a2 = args.get(2).map(|s| s.as_str()).unwrap_or("");
        match sub.as_str() {
            "status" | "info" => (true, self.wm_status_json()),
            "nodes" | "windows" | "ls" => (
                true,
                serde_json::to_value(&self.places.wm_latest.windows).unwrap_or_default(),
            ),
            "workspaces" => (
                true,
                serde_json::to_value(&self.places.wm_latest.workspaces).unwrap_or_default(),
            ),
            "ws" | "workspace" => {
                if a1.is_empty() {
                    return (
                        true,
                        serde_json::to_value(&self.places.wm_latest.workspaces).unwrap_or_default(),
                    );
                }
                self.dispatch_wm_shell_cmd(&format!("WS_SWITCH {a1}")).await
            }
            "move-ws" | "move_ws" => {
                if a1.is_empty() {
                    return (false, serde_json::json!({ "error": "usage: wm move-ws <1..4> [id]" }));
                }
                let cmd = if a2.is_empty() {
                    format!("WS_MOVE {a1}")
                } else {
                    format!("WS_MOVE {a1} {a2}")
                };
                self.dispatch_wm_shell_cmd(&cmd).await
            }
            "focus" => match a1.to_ascii_lowercase().as_str() {
                "left" | "right" | "up" | "down" | "prev" | "next" => {
                    self.dispatch_wm_shell_cmd(&format!("FOCUS_DIR {}", a1.to_ascii_lowercase())).await
                }
                "layer" | "float" | "tiled" => {
                    self.dispatch_wm_shell_cmd("FOCUS_LAYER_TOGGLE").await
                }
                "" => (false, serde_json::json!({ "error": "usage: wm focus <left|right|up|down|prev|next|layer|id>" })),
                _ => self.dispatch_wm_shell_cmd(&format!("FOCUS {a1}")).await,
            },
            "swap" => match a1.to_ascii_lowercase().as_str() {
                "master" | "main" => self.dispatch_wm_shell_cmd("SWAP_MASTER").await,
                "left" | "right" | "up" | "down" => {
                    self.dispatch_wm_shell_cmd(&format!("SWAP_DIR {}", a1.to_ascii_lowercase())).await
                }
                _ => (false, serde_json::json!({ "error": "usage: wm swap <left|right|up|down|master>" })),
            },
            "col" | "column" => match a1.to_ascii_lowercase().as_str() {
                "left" | "right" => {
                    self.dispatch_wm_shell_cmd(&format!("MOVE_COL {}", a1.to_ascii_lowercase())).await
                }
                "tabbed" | "stack" | "toggle" => {
                    self.dispatch_wm_shell_cmd("TOGGLE_COL_TABBED").await
                }
                "ratio" => {
                    let col = if args.len() >= 4 { a2 } else { "0" };
                    let pct = if args.len() >= 4 { args[3].as_str() } else { a2 };
                    if pct.is_empty() {
                        return (false, serde_json::json!({ "error": "usage: wm col ratio [col] <pct>" }));
                    }
                    self.dispatch_wm_shell_cmd(&format!("COL_RATIO {col} {pct}")).await
                }
                _ => (false, serde_json::json!({ "error": "usage: wm col <left|right|tabbed|ratio [col] <pct>>" })),
            },
            "float" => {
                let cmd = if a1.is_empty() {
                    "TOGGLE_FLOAT".to_string()
                } else {
                    format!("TOGGLE_FLOAT {a1}")
                };
                self.dispatch_wm_shell_cmd(&cmd).await
            }
            "float-set" | "float_set" => {
                if args.len() < 6 {
                    return (false, serde_json::json!({ "error": "usage: wm float-set <id> <x> <y> <w> <h>" }));
                }
                let cmd = format!("FLOAT_SET {} {} {} {} {}", args[1], args[2], args[3], args[4], args[5]);
                self.dispatch_wm_shell_cmd(&cmd).await
            }
            "fullscreen" | "fs" => {
                let cmd = if a1.is_empty() {
                    "TOGGLE_FULLSCREEN".to_string()
                } else {
                    format!("TOGGLE_FULLSCREEN {a1}")
                };
                self.dispatch_wm_shell_cmd(&cmd).await
            }
            "scratch" | "scratchpad" => match a1.to_ascii_lowercase().as_str() {
                "" | "toggle" => self.dispatch_wm_shell_cmd("SCRATCHPAD_TOGGLE").await,
                "send" => {
                    let cmd = if a2.is_empty() {
                        "SCRATCHPAD_SEND".to_string()
                    } else {
                        format!("SCRATCHPAD_SEND {a2}")
                    };
                    self.dispatch_wm_shell_cmd(&cmd).await
                }
                _ => (false, serde_json::json!({ "error": "usage: wm scratch [toggle|send [id]]" })),
            },
            "preset" | "layout" => {
                if a1.is_empty() {
                    return (false, serde_json::json!({ "error": "usage: wm preset <studio|two_col|three_col|monocle|reset>" }));
                }
                self.dispatch_wm_shell_cmd(&format!("LAYOUT_PRESET {}", a1.to_ascii_lowercase())).await
            }
            "tab" => match a1.to_ascii_lowercase().as_str() {
                "next" => self.dispatch_wm_shell_cmd("TAB_NEXT").await,
                "prev" => self.dispatch_wm_shell_cmd("TAB_PREV").await,
                _ if !a1.is_empty() && !a2.is_empty() => {
                    self.dispatch_wm_shell_cmd(&format!("SELECT_TAB {a1} {a2}")).await
                }
                _ => (false, serde_json::json!({ "error": "usage: wm tab <next|prev|<col> <idx>>" })),
            },
            "split" => match a1.to_ascii_lowercase().as_str() {
                "left" => self.dispatch_wm_shell_cmd("SPLIT_X_LEFT").await,
                "right" => self.dispatch_wm_shell_cmd("SPLIT_X_RIGHT").await,
                "up" => self.dispatch_wm_shell_cmd("SPLIT_Y_UP").await,
                "down" => self.dispatch_wm_shell_cmd("SPLIT_Y_DOWN").await,
                "reset" => self.dispatch_wm_shell_cmd("SPLIT_RESET").await,
                _ => (false, serde_json::json!({ "error": "usage: wm split <left|right|up|down|reset>" })),
            },
            other => (
                false,
                serde_json::json!({ "error": format!("unknown wm subcommand `{other}`") }),
            ),
        }
    }

    async fn dispatch_wm_shell_cmd(&mut self, cmd: &str) -> (bool, serde_json::Value) {
        match self.places.send_wm(cmd).await {
            Ok(plan) => {
                self.sync_focused_instance_from_plan(&plan);
                let _ = self.apply_scene().await;
                if let Some(ref err) = plan.error {
                    (false, serde_json::json!({ "ok": false, "error": err }))
                } else {
                    (true, self.wm_status_json())
                }
            }
            Err(e) => (false, serde_json::json!({ "ok": false, "error": format!("{e:#}") })),
        }
    }

    fn sync_focused_instance_from_plan(&mut self, plan: &ScenePlan) {
        if self.instances.get(&plan.focused).is_some() {
            self.focused_instance = Some(plan.focused.clone());
        } else {
            self.focused_instance = None;
        }
    }

    async fn eval_repl_line(&mut self, raw_line: &str) -> serde_json::Value {
        let line = raw_line.trim();

        // Multi-line `:paste` buffering mode — collect raw lines verbatim until `:end` (or Ctrl-D) / `:cancel` (or Ctrl-C)!
        if self.repl.paste_active {
            if line == ":cancel" || line == ":abort" {
                self.repl.paste_active = false;
                self.shell_state.paste_active = false;
                self.repl.paste_target_unit = None;
                self.repl.paste_buf.clear();
                return serde_json::json!({ "ok": true, "paste_cancelled": true });
            }
            if line == ":end" || line == ":done" || line == ":run" {
                let pasted = std::mem::take(&mut self.repl.paste_buf).join("\n");
                let target = self.repl.paste_target_unit.take();
                self.repl.paste_active = false;
                self.shell_state.paste_active = false;
                if pasted.trim().is_empty() {
                    return serde_json::json!({ "ok": true, "note": "paste buffer was empty" });
                }
                let has_main = pasted.lines().any(|l| {
                    let t = l.trim_start();
                    t.starts_with("pub fn main(") || t.starts_with("fn main(")
                });
                if let Some(unit_name) = target {
                    let src = if has_main {
                        pasted
                    } else {
                        self.repl.build_source(None, Some(&pasted))
                    };
                    return self.compile_hirsel_unit(&unit_name, &src).await;
                }
                let candidate = if has_main {
                    pasted.clone()
                } else {
                    self.repl.build_source(None, Some(&pasted))
                };
                let res = self.run_hirsel(&candidate, false, None).await;
                if res["ok"].as_bool() == Some(true) && !has_main {
                    self.repl.stmts.push(pasted);
                }
                return res;
            }
            self.repl.paste_buf.push(raw_line.to_string());
            return serde_json::json!({
                "ok": true,
                "paste_buffered": true,
                "line_no": self.repl.paste_buf.len(),
            });
        }

        if line.is_empty() {
            return serde_json::json!({ "ok": true, "repl": self.repl.state_json() });
        }
        self.repl.history.push(line.to_string());

        // Meta REPL commands (`:paste [name]`, `:exit`, `:unit <name>`, `:save <name>`, `:run <name> ...`, `:units`, `:show`, `:clear`, `:undo`, `:drop <name>`, `:help`)
        if line == ":paste" {
            self.repl.active = true;
            self.shell_state.repl_active = true;
            self.repl.paste_active = true;
            self.shell_state.paste_active = true;
            self.repl.paste_target_unit = None;
            self.repl.paste_buf.clear();
            return serde_json::json!({ "ok": true, "paste_started": true });
        }
        if let Some(rest) = line.strip_prefix(":paste ") {
            let name = rest.trim().to_string();
            if !HirselReplState::is_valid_unit_name(&name) {
                return serde_json::json!({
                    "ok": false,
                    "error": format!("invalid unit name `{name}` (use letters, digits, `_`, `-`)")
                });
            }
            self.repl.active = true;
            self.shell_state.repl_active = true;
            self.repl.paste_active = true;
            self.shell_state.paste_active = true;
            self.repl.paste_target_unit = Some(name.clone());
            self.repl.paste_buf.clear();
            return serde_json::json!({ "ok": true, "paste_started": true, "target_unit": name });
        }
        if line == ":exit" || line == ":q" || line == "exit" || line == "quit" {
            self.repl.active = false;
            self.shell_state.repl_active = false;
            self.repl.paste_active = false;
            self.shell_state.paste_active = false;
            self.repl.paste_buf.clear();
            return serde_json::json!({ "ok": true, "mode": "shell", "note": "Exited Hirsel REPL -> hirsel-sh" });
        }
        if line == ":help" || line == ":?" {
            return serde_json::json!({
                "ok": true,
                "commands": {
                    ":paste [name]": "Enter multi-line paste mode (`:end`/Ctrl-D to run or compile unit, `:cancel`/Ctrl-C to abort)",
                    "fn / struct / enum / type": "Define reusable Hirsel declarations in REPL session",
                    "let x = ...": "Add persistent binding to REPL session",
                    "<stmt>": "Evaluate immediately against live OS state (`os.*`)",
                    ":unit <name> / :save <name>": "Compile current REPL session into a runnable shell Unit (0ms run!)",
                    "<name> [args...] / :run <name>": "Run a compiled unit immediately",
                    ":units": "List all dynamically compiled runnable units",
                    ":show": "Show accumulated REPL Hirsel source",
                    ":undo": "Pop last REPL binding/declaration",
                    ":clear": "Reset REPL buffer",
                    ":drop <name>": "Unload & delete a compiled unit",
                    ":exit / :q": "Return to hirsel-sh prompt",
                }
            });
        }
        if line == ":show" {
            return serde_json::json!({
                "ok": true,
                "decls": self.repl.decls.len(),
                "stmts": self.repl.stmts.len(),
                "source": self.repl.build_source(None, None),
            });
        }
        if line == ":clear" {
            self.repl.decls.clear();
            self.repl.stmts.clear();
            return serde_json::json!({ "ok": true, "cleared": true });
        }
        if line == ":undo" {
            let popped = self
                .repl
                .stmts
                .pop()
                .or_else(|| self.repl.decls.pop());
            return serde_json::json!({ "ok": popped.is_some(), "popped": popped });
        }
        if line == ":units" {
            return serde_json::json!({ "ok": true, "units": self.repl.summary_rows() });
        }
        if let Some(rest) = line.strip_prefix(":unit ").or_else(|| line.strip_prefix(":save ")) {
            let mut sp = rest.trim().splitn(2, char::is_whitespace);
            let name = sp.next().unwrap_or("").trim().to_string();
            let inline_code = sp.next().map(|s| s.trim()).unwrap_or("");
            let src = if inline_code.is_empty() {
                self.repl.snapshot_unit_source()
            } else {
                self.repl.build_source(None, Some(inline_code))
            };
            return self.compile_hirsel_unit(&name, &src).await;
        }
        if let Some(rest) = line.strip_prefix(":run ") {
            let toks = shell::tokenize(rest);
            let name = toks.first().cloned().unwrap_or_default();
            let args = if toks.len() > 1 { toks[1..].to_vec() } else { Vec::new() };
            return self.run_hirsel_unit(&name, &args).await;
        }
        if let Some(rest) = line.strip_prefix(":drop ") {
            return self.drop_hirsel_unit(rest.trim()).await;
        }

        // Allow invoking already-compiled runnable Units directly inside the REPL (`calc 21`)!
        let toks = shell::tokenize(line);
        if let Some(first) = toks.first() {
            if self.repl.units.contains_key(first) {
                let args = if toks.len() > 1 { toks[1..].to_vec() } else { Vec::new() };
                return self.run_hirsel_unit(first, &args).await;
            }
        }

        // Hirsel declaration (`fn`, `struct`, `enum`, `type`, `const`): type-check and commit to REPL decls!
        if HirselReplState::is_declaration(line) {
            let candidate = self.repl.build_source(Some(line), None);
            let chk = self.run_hirsel(&candidate, true, None).await;
            if chk["ok"].as_bool() == Some(true) {
                self.repl.decls.push(line.to_string());
                return serde_json::json!({
                    "ok": true,
                    "kind": "decl",
                    "committed": line,
                    "decls_count": self.repl.decls.len(),
                    "compile_ms": chk["compile_ms"],
                });
            }
            return chk;
        }

        // Hirsel `let` binding: compile & evaluate with buffer; commit on success!
        if HirselReplState::is_binding(line) {
            let candidate = self.repl.build_source(None, Some(line));
            let res = self.run_hirsel(&candidate, false, None).await;
            if res["ok"].as_bool() == Some(true) {
                self.repl.stmts.push(line.to_string());
                return serde_json::json!({
                    "ok": true,
                    "kind": "binding",
                    "committed": line,
                    "stmts_count": self.repl.stmts.len(),
                    "logs": res["logs"],
                    "compile_ms": res["compile_ms"],
                    "run_ms": res["run_ms"],
                });
            }
            return res;
        }

        // Executable statement: evaluate against live REPL context and remember in `stmts` if clean!
        let candidate = self.repl.build_source(None, Some(line));
        let res = self.run_hirsel(&candidate, false, None).await;
        if res["ok"].as_bool() == Some(true) {
            self.repl.stmts.push(line.to_string());
        }
        res
    }

    async fn exec_shell_cmd(&mut self, raw: &str) -> ShellExecResponse {
        self.exec_shell_cmd_with_cols(raw, None).await
    }

    async fn exec_shell_cmd_with_cols(
        &mut self,
        raw: &str,
        cols_override: Option<usize>,
    ) -> ShellExecResponse {
        if let Some(ref r) = self.places.wm_latest.layout.vm_dev {
            let gui_cols = painter::shell_cols_for_width(r.w.max(64) as u32);
            self.shell_state.reflow_for_cols(gui_cols);
        }
        let target_cols = cols_override.unwrap_or(self.shell_state.current_cols);
        let trimmed = raw.trim();
        if !self.repl.paste_active {
            self.shell_state.record_history(trimmed);
        }
        let prompt_prefix = if self.repl.paste_active {
            "│ "
        } else if self.repl.active {
            "repl › "
        } else {
            "› "
        };
        let prompt_line = if self.repl.paste_active {
            format!("{prompt_prefix}{raw}")
        } else {
            format!("{prompt_prefix}{trimmed}")
        };

        // When interactive Hirsel REPL mode is active, route every typed line directly into the REPL!
        if self.repl.active {
            let input_for_repl = if self.repl.paste_active { raw } else { trimmed };
            let val = self.eval_repl_line(input_for_repl).await;
            let ok = val["ok"].as_bool().unwrap_or(false);
            let table = shell::format_repl_value(&val, target_cols);
            let gui_text = shell::format_repl_value(&val, self.shell_state.current_cols);
            self.shell_state.push_output(&prompt_line);
            if !gui_text.is_empty() {
                if ok {
                    self.shell_state.push_output(&gui_text);
                } else {
                    self.shell_state.push_output(&format!("err: {gui_text}"));
                }
            }
            self.shell_state.last_command = trimmed.to_string();
            self.shell_state.last_value = val.clone();
            self.shell_state.last_table = table.clone();
            self.shell_state.last_ok = ok;
            if self.dev_attached {
                let _ = self.apply_scene().await;
            }
            return ShellExecResponse {
                ok,
                command: trimmed.to_string(),
                expanded: trimmed.to_string(),
                value: val,
                table,
                defs_count: self.shell_state.defs.len(),
                repl_active: self.shell_state.repl_active,
                paste_active: self.shell_state.paste_active,
            };
        }

        let parsed = shell::parse_line(trimmed, &self.shell_state.defs);
        let is_clear = matches!(parsed.builtin, ShellBuiltin::Clear);
        let mut ok = true;
        let base_val: serde_json::Value = match parsed.builtin {
            ShellBuiltin::Help => shell::help_value(),
            ShellBuiltin::Clear => {
                self.shell_state.clear_output();
                serde_json::json!({ "cleared": true })
            }
            ShellBuiltin::Defs => {
                let rows: Vec<serde_json::Value> = self
                    .shell_state
                    .defs
                    .iter()
                    .map(|(k, v)| serde_json::json!({ "name": k, "body": v }))
                    .collect();
                serde_json::Value::Array(rows)
            }
            ShellBuiltin::Def { name, body } => {
                if name.is_empty() || body.is_empty() {
                    ok = false;
                    serde_json::json!({ "error": "usage: def <name> = <pipeline>" })
                } else {
                    self.shell_state.defs.insert(name.clone(), body.clone());
                    self.shell_state.persist();
                    serde_json::json!({ "defined": name, "body": body, "persisted": "/data/shell.json" })
                }
            }
            ShellBuiltin::Undef { name } => {
                let existed = self.shell_state.defs.remove(&name).is_some();
                self.shell_state.persist();
                serde_json::json!({ "removed": name, "existed": existed })
            }
            ShellBuiltin::History => {
                let rows: Vec<serde_json::Value> = self
                    .shell_state
                    .history
                    .iter()
                    .enumerate()
                    .map(|(i, c)| serde_json::json!({ "idx": i + 1, "cmd": c }))
                    .collect();
                serde_json::Value::Array(rows)
            }
            ShellBuiltin::Ps => {
                let snap = self.collect_activity().await;
                serde_json::to_value(&snap.processes).unwrap_or_default()
            }
            ShellBuiltin::Mem => {
                let snap = self.collect_activity().await;
                serde_json::to_value(&snap.memory).unwrap_or_default()
            }
            ShellBuiltin::Cpu => {
                let snap = self.collect_activity().await;
                serde_json::to_value(&snap.cpus).unwrap_or_default()
            }
            ShellBuiltin::FsLs { path } => match shell::sanitize_fs_path(&path, false) {
                Ok(safe) => match std::fs::read_dir(&safe) {
                    Ok(rd) => {
                        let mut rows = Vec::new();
                        for ent in rd.flatten() {
                            let name = ent.file_name().to_string_lossy().to_string();
                            let meta = ent.metadata().ok();
                            let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
                            let bytes = meta.as_ref().map(|m| m.len()).unwrap_or(0);
                            rows.push(serde_json::json!({
                                "name": name,
                                "kind": if is_dir { "dir" } else { "file" },
                                "bytes": bytes,
                            }));
                        }
                        rows.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
                        serde_json::Value::Array(rows)
                    }
                    Err(e) => {
                        ok = false;
                        serde_json::json!({ "error": format!("ls {safe}: {e}") })
                    }
                },
                Err(e) => {
                    ok = false;
                    serde_json::json!({ "error": e })
                }
            },
            ShellBuiltin::FsCat { path } => match shell::sanitize_fs_path(&path, false) {
                Ok(safe) => match std::fs::read_to_string(&safe) {
                    Ok(txt) => serde_json::Value::String(txt),
                    Err(e) => {
                        ok = false;
                        serde_json::json!({ "error": format!("cat {safe}: {e}") })
                    }
                },
                Err(e) => {
                    ok = false;
                    serde_json::json!({ "error": e })
                }
            },
            ShellBuiltin::FsWrite { path, content } => match shell::sanitize_fs_path(&path, true) {
                Ok(safe) => {
                    use std::io::Write as _;
                    match std::fs::File::create(&safe).and_then(|mut f| {
                        f.write_all(content.as_bytes())?;
                        f.sync_all()
                    }) {
                        Ok(()) => serde_json::json!({ "wrote": safe, "bytes": content.len() }),
                        Err(e) => {
                            ok = false;
                            serde_json::json!({ "error": format!("write {safe}: {e}") })
                        }
                    }
                }
                Err(e) => {
                    ok = false;
                    serde_json::json!({ "error": e })
                }
            },
            ShellBuiltin::FsRm { path } => match shell::sanitize_fs_path(&path, true) {
                Ok(safe) => match std::fs::remove_file(&safe) {
                    Ok(()) => serde_json::json!({ "removed": safe }),
                    Err(e) => {
                        ok = false;
                        serde_json::json!({ "error": format!("rm {safe}: {e}") })
                    }
                },
                Err(e) => {
                    ok = false;
                    serde_json::json!({ "error": e })
                }
            },
            ShellBuiltin::Net => {
                let eg = egress_health(&self.egress).await.ok();
                serde_json::json!({
                    "mode": self.settings.net_mode,
                    "dns_primary": self.settings.dns_primary,
                    "dns_secondary": self.settings.dns_secondary,
                    "wifi_enabled": self.settings.wifi_enabled,
                    "wifi_ssid": self.settings.wifi_ssid,
                    "egress_active": self.places.wm_latest.agent_conn,
                    "tls_roots": eg.as_ref().and_then(|v| v["tls_roots"].as_u64()).unwrap_or(0),
                })
            }
            ShellBuiltin::Rooms { set } => {
                if let Some(r) = set {
                    if !self.apply_theme_room(&r).await {
                        ok = false;
                        serde_json::json!({ "error": format!("unknown room `{r}` (darkroom|paper|folio|gallery|blueprint|conservatory)") })
                    } else {
                        serde_json::json!({ "active": self.active_theme, "room": self.places.wm_latest.room })
                    }
                } else {
                    serde_json::json!({
                        "active": self.active_theme,
                        "available": ["darkroom", "paper", "folio", "gallery", "blueprint", "conservatory"]
                    })
                }
            }
            ShellBuiltin::Scale { pct } => {
                if let Some(p) = pct {
                    self.apply_ui_scale(p).await;
                }
                serde_json::json!({
                    "ui_scale_pct": self.settings.ui_scale_pct,
                    "phys": format!("{}x{}", self.phys_w, self.phys_h),
                    "logical": format!("{}x{}", self.places.wm_latest.w, self.places.wm_latest.h),
                })
            }
            ShellBuiltin::Board => {
                serde_json::to_value(&self.places.board_latest.cards).unwrap_or_default()
            }
            ShellBuiltin::Tree => {
                let _ = self.collect_activity().await;
                let (tree, _) = self.build_tree_and_stdin();
                tree
            }
            ShellBuiltin::Apps => {
                serde_json::Value::Array(self.app_registry.summary_list())
            }
            ShellBuiltin::AppRun { name } => {
                let res = self.run_live_app(&name).await;
                ok = res["ok"].as_bool().unwrap_or(false);
                res
            }
            ShellBuiltin::AppSource { name } => {
                if let Some(u) = self.repl.units.get(&name) {
                    serde_json::Value::String(u.source.clone())
                } else if let Some(rec) = self.app_registry.get(&name) {
                    serde_json::Value::String(rec.source.clone())
                } else {
                    ok = false;
                    serde_json::json!({ "error": format!("unit or app `{name}` not found") })
                }
            }
            ShellBuiltin::AppRollback { name } => {
                let res = self.rollback_live_app(&name).await;
                ok = res["ok"].as_bool().unwrap_or(false);
                res
            }
            ShellBuiltin::Audit => {
                let rows: Vec<serde_json::Value> = self
                    .audit_log
                    .iter()
                    .enumerate()
                    .map(|(i, e)| serde_json::json!({ "idx": i + 1, "entry": e }))
                    .collect();
                serde_json::Value::Array(rows)
            }
            ShellBuiltin::Egress => match egress_health(&self.egress).await {
                Ok(v) => v,
                Err(e) => {
                    ok = false;
                    serde_json::json!({ "error": format!("{e:#}") })
                }
            },
            ShellBuiltin::System => {
                let snap = self.collect_activity().await;
                serde_json::json!({
                    "os": "Hirsel-OS Desktop",
                    "arch": snap.arch,
                    "uptime_sec": snap.uptime_sec,
                    "cpus": snap.num_cpus,
                    "ram_used_mb": snap.memory.used_mb,
                    "ram_total_mb": snap.memory.total_mb,
                    "theme": self.active_theme,
                    "ui_scale_pct": self.settings.ui_scale_pct,
                    "hirsel_eval": self.eval_client.is_some(),
                })
            }
            ShellBuiltin::Hirsel { code } => {
                let res = self.run_hirsel(&code, false, None).await;
                ok = res["ok"].as_bool().unwrap_or(false);
                res
            }
            ShellBuiltin::Js { code } => match self.js_client.as_mut() {
                Some(js) => match js.eval(&code).await {
                    Ok(v) => v,
                    Err(e) => {
                        ok = false;
                        serde_json::json!({ "error": format!("{e:#}") })
                    }
                },
                None => {
                    ok = false;
                    serde_json::json!({ "error": "hirsel-js unavailable" })
                }
            },
            ShellBuiltin::Agent { goal } => {
                serde_json::json!({ "note": format!("use Figments Agent or POST /_hirsel/agent-run for `{goal}`") })
            }
            ShellBuiltin::Vm { cmd } => match self.run_dev_exec(cmd).await {
                Ok(r) => {
                    ok = r.exit_code == 0;
                    serde_json::json!({ "exit_code": r.exit_code, "stdout": r.stdout })
                }
                Err(e) => {
                    ok = false;
                    serde_json::json!({ "error": format!("{e:#}") })
                }
            },
            ShellBuiltin::Acp { sub, arg } => match sub.as_str() {
                "providers" | "status" | "list" => {
                    let raw = self.acp_bus.list_providers().await.unwrap_or_default();
                    let v: serde_json::Value = serde_json::from_str(&raw).unwrap_or_default();
                    self.acp_cache = v.clone();
                    if sub == "providers" || sub == "list" {
                        let rows: Vec<serde_json::Value> = v["providers"]
                            .as_array()
                            .map(|arr| {
                                arr.iter()
                                    .map(|p| {
                                        serde_json::json!({
                                            "provider": p["id"],
                                            "vm": p["vm_name"],
                                            "vm_state": p["vm_state"],
                                            "backend": p["active_backend"],
                                            "sealed_key": p["sealed_key_live"],
                                            "reqs": p["usage"]["requests"],
                                        })
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        serde_json::Value::Array(rows)
                    } else {
                        v
                    }
                }
                "models" => {
                    let raw = self.acp_bus.list_providers().await.unwrap_or_default();
                    let v: serde_json::Value = serde_json::from_str(&raw).unwrap_or_default();
                    let mut rows = Vec::new();
                    if let Some(arr) = v["providers"].as_array() {
                        for p in arr {
                            let pid = p["id"].as_str().unwrap_or("");
                            let def = p["default_model"].as_str().unwrap_or("");
                            if let Some(ms) = p["models"].as_array() {
                                for m in ms {
                                    let mid = m.as_str().unwrap_or("");
                                    rows.push(serde_json::json!({
                                        "provider": pid,
                                        "model": mid,
                                        "default": mid == def,
                                        "backend": p["active_backend"],
                                    }));
                                }
                            }
                        }
                    }
                    serde_json::Value::Array(rows)
                }
                "sessions" => {
                    let raw = self.acp_bus.control("get_sessions", "").await.unwrap_or_default();
                    let v: serde_json::Value = serde_json::from_str(&raw).unwrap_or_default();
                    v["sessions"].clone()
                }
                "usage" => {
                    let raw = self.acp_broker.usage().await.unwrap_or_default();
                    serde_json::from_str(&raw).unwrap_or_default()
                }
                "boot" => {
                    let raw = self.acp_bus.control("vm_boot", &arg).await.unwrap_or_default();
                    let v: serde_json::Value = serde_json::from_str(&raw).unwrap_or_default();
                    ok = v["ok"].as_bool().unwrap_or(false);
                    v
                }
                "stop" => {
                    let raw = self.acp_bus.control("vm_stop", &arg).await.unwrap_or_default();
                    let v: serde_json::Value = serde_json::from_str(&raw).unwrap_or_default();
                    ok = v["ok"].as_bool().unwrap_or(false);
                    v
                }
                "mode" => {
                    let raw = self.acp_bus.control("set_approval_mode", &arg).await.unwrap_or_default();
                    let v: serde_json::Value = serde_json::from_str(&raw).unwrap_or_default();
                    ok = v["ok"].as_bool().unwrap_or(false);
                    v
                }
                _ => {
                    ok = false;
                    serde_json::json!({ "error": "usage: acp providers|status|models|sessions|usage|boot <p>|stop <p>|mode <read-only|supervised|auto-apps>" })
                }
            },
            ShellBuiltin::Ask { tier, prompt } => {
                let req = serde_json::json!({
                    "caller": "hirsel-sh",
                    "tier": tier,
                    "prompt": prompt,
                })
                .to_string();
                let raw = self
                    .acp_broker
                    .complete(&req)
                    .await
                    .unwrap_or_else(|e| serde_json::json!({ "ok": false, "error": format!("{e}") }).to_string());
                let v: serde_json::Value = serde_json::from_str(&raw).unwrap_or_default();
                ok = v["ok"].as_bool().unwrap_or(false);
                if ok {
                    serde_json::json!({
                        "provider": v["provider"],
                        "model": v["model"],
                        "backend": v["backend"],
                        "answer": v["text"],
                    })
                } else {
                    v
                }
            }
            ShellBuiltin::Repl { line } => match line {
                None => {
                    self.repl.active = true;
                    self.shell_state.repl_active = true;
                    serde_json::json!({
                        "mode": "hirsel-repl",
                        "decls": self.repl.decls.len(),
                        "stmts": self.repl.stmts.len(),
                        "units": self.repl.units.len(),
                        "hint": "Define `fn`s & `let`s, then run `:unit <name>` to compile a 0ms runnable shell unit. `:exit` to leave."
                    })
                }
                Some(code) => {
                    let v = self.eval_repl_line(&code).await;
                    ok = v["ok"].as_bool().unwrap_or(false);
                    if v.get("paste_started").and_then(|x| x.as_bool()) == Some(true) {
                        serde_json::Value::String(shell::format_repl_value(&v, target_cols))
                    } else {
                        v
                    }
                }
            },
            ShellBuiltin::Units => serde_json::Value::Array(self.repl.summary_rows()),
            ShellBuiltin::Unit { sub, name, rest } => match sub.as_str() {
                "list" | "ls" => serde_json::Value::Array(self.repl.summary_rows()),
                "compile" | "build" => {
                    let src = if rest.trim().is_empty() {
                        self.repl.snapshot_unit_source()
                    } else {
                        rest
                    };
                    let v = self.compile_hirsel_unit(&name, &src).await;
                    ok = v["ok"].as_bool().unwrap_or(false);
                    v
                }
                "run" => {
                    let uargs = shell::tokenize(&rest);
                    let v = self.run_hirsel_unit(&name, &uargs).await;
                    ok = v["ok"].as_bool().unwrap_or(false);
                    if ok && !v["json_out"].is_null() {
                        v["json_out"].clone()
                    } else {
                        v
                    }
                }
                "show" | "src" => match self.repl.units.get(&name) {
                    Some(u) => serde_json::to_value(u).unwrap_or_default(),
                    None => {
                        ok = false;
                        serde_json::json!({ "error": format!("unit `{name}` not found") })
                    }
                },
                "rm" | "drop" | "delete" => {
                    let v = self.drop_hirsel_unit(&name).await;
                    ok = v["ok"].as_bool().unwrap_or(false);
                    v
                }
                _ => {
                    ok = false;
                    serde_json::json!({ "error": "usage: unit list|compile <name> [code]|run <name> [args...]|show <name>|rm <name>" })
                }
            },
            ShellBuiltin::Which { name } => {
                let v = self.which_command(&name);
                ok = v["ok"].as_bool().unwrap_or(false);
                v
            }
            ShellBuiltin::Spawn { unit, args, target, floating, workspace } => {
                match instances::RenderTarget::parse(&target) {
                    Some(rt) => {
                        let v = self
                            .spawn_instance_with_opts(&unit, &args, rt, floating, workspace)
                            .await;
                        ok = v["ok"].as_bool().unwrap_or(false);
                        v
                    }
                    None => {
                        ok = false;
                        serde_json::json!({
                            "error": format!("invalid renderer `{target}` (use `flatland` or `figments`)")
                        })
                    }
                }
            }
            ShellBuiltin::Instances => self.instances.to_summary_rows(),
            ShellBuiltin::Send { id, event, value } => {
                if id.is_empty() || event.is_empty() {
                    ok = false;
                    serde_json::json!({ "error": "usage: send <instance_id> <event> [value]" })
                } else {
                    let v = self.dispatch_instance_event(&id, &event, "", &value).await;
                    ok = v["ok"].as_bool().unwrap_or(false);
                    v
                }
            }
            ShellBuiltin::MoveInstance { id, target } => {
                match instances::RenderTarget::parse(&target) {
                    Some(rt) => {
                        let v = self.move_instance(&id, rt).await;
                        ok = v["ok"].as_bool().unwrap_or(false);
                        v
                    }
                    None => {
                        ok = false;
                        serde_json::json!({
                            "error": format!("usage: move <instance_id> flatland|figments (got `{target}`)")
                        })
                    }
                }
            }
            ShellBuiltin::CloseInstance { id } => {
                let v = self.close_instance(&id).await;
                ok = v["ok"].as_bool().unwrap_or(false);
                v
            }
            ShellBuiltin::Wm { args } => {
                let (wm_ok, v) = self.exec_wm_subcommand(&args).await;
                ok = wm_ok;
                v
            }
            ShellBuiltin::Devices { mode } => match hw::collect_device_tree().await {
                Ok(nodes) => match mode.as_str() {
                    "pci" => hw::pci_rows(&nodes),
                    "usb" => hw::usb_rows(&nodes),
                    "unbound" | "missing" => hw::unbound_rows(&nodes),
                    "dump" | "save" => match hw::write_hw_report(&nodes) {
                        Ok(v) => v,
                        Err(e) => {
                            ok = false;
                            serde_json::json!({ "ok": false, "error": format!("{e:#}") })
                        }
                    },
                    "raw" | "full" => serde_json::json!({
                        "total_nodes": nodes.len(),
                        "pci": hw::pci_rows(&nodes),
                        "usb": hw::usb_rows(&nodes),
                        "unbound": hw::unbound_rows(&nodes),
                        "nodes": nodes,
                    }),
                    _ => hw::all_rows(&nodes),
                },
                Err(e) => {
                    ok = false;
                    serde_json::json!({ "ok": false, "error": format!("device tree unavailable: {e:#}") })
                }
            },
            ShellBuiltin::Power { action } => {
                let _ = self.tx.unbounded_send(ShellMsg::PowerAction { action });
                serde_json::json!({
                    "ok": true,
                    "action": action,
                    "message": if action == "reboot" {
                        "Initiating graceful reboot via fuchsia.hardware.power.statecontrol/Admin..."
                    } else {
                        "Initiating graceful shutdown via fuchsia.hardware.power.statecontrol/Admin..."
                    }
                })
            }
            ShellBuiltin::Ssh { sub, rest } => match sub.as_str() {
                "status" | "info" => self
                    .ssh_state
                    .lock()
                    .map(|s| s.status_json())
                    .unwrap_or_else(|_| serde_json::json!({ "error": "ssh state lock" })),
                "keys" => self
                    .ssh_state
                    .lock()
                    .map(|s| s.keys_json())
                    .unwrap_or_else(|_| serde_json::json!([])),
                "key_add" => {
                    let res = self
                        .ssh_state
                        .lock()
                        .map_err(|_| anyhow::anyhow!("ssh state lock"))
                        .and_then(|mut s| s.add_authorized_key(&rest));
                    match res {
                        Ok(k) => {
                            self.audit_log.push(format!("ssh KEY ADD {} {}", k.fingerprint, k.comment));
                            self.persist_state();
                            serde_json::json!({
                                "added": true,
                                "type": k.key_type,
                                "fingerprint": k.fingerprint,
                                "comment": k.comment,
                            })
                        }
                        Err(e) => {
                            ok = false;
                            serde_json::json!({ "error": format!("{e:#}") })
                        }
                    }
                }
                "key" => {
                    let mut sp = rest.split_whitespace();
                    let act = sp.next().unwrap_or("ls");
                    match act {
                        "ls" | "list" => self
                            .ssh_state
                            .lock()
                            .map(|s| s.keys_json())
                            .unwrap_or_else(|_| serde_json::json!([])),
                        "rm" | "del" => {
                            let idx = sp.next().and_then(|s| s.parse::<usize>().ok()).unwrap_or(0);
                            let res = self
                                .ssh_state
                                .lock()
                                .map_err(|_| anyhow::anyhow!("ssh state lock"))
                                .and_then(|mut s| s.remove_authorized_key(idx));
                            match res {
                                Ok(fp) => {
                                    self.audit_log.push(format!("ssh KEY RM {fp}"));
                                    self.persist_state();
                                    serde_json::json!({ "removed": fp })
                                }
                                Err(e) => {
                                    ok = false;
                                    serde_json::json!({ "error": format!("{e:#}") })
                                }
                            }
                        }
                        _ => {
                            ok = false;
                            serde_json::json!({ "error": "usage: ssh key ls | ssh key add <ssh-ed25519 ...> | ssh key rm <idx>" })
                        }
                    }
                }
                "passwd" => {
                    let res = self
                        .ssh_state
                        .lock()
                        .map_err(|_| anyhow::anyhow!("ssh state lock"))
                        .and_then(|mut s| s.set_password(&rest));
                    match res {
                        Ok(()) => {
                            self.audit_log.push("ssh PASSWD updated".to_string());
                            self.persist_state();
                            serde_json::json!({ "password_updated": true })
                        }
                        Err(e) => {
                            ok = false;
                            serde_json::json!({ "error": format!("{e:#}") })
                        }
                    }
                }
                "password" => {
                    let enable = match rest.trim() {
                        "on" | "true" | "1" | "enable" => Some(true),
                        "off" | "false" | "0" | "disable" => Some(false),
                        _ => None,
                    };
                    if let Some(en) = enable {
                        let res = self
                            .ssh_state
                            .lock()
                            .map_err(|_| anyhow::anyhow!("ssh state lock"))
                            .and_then(|mut s| s.set_password_auth(en));
                        match res {
                            Ok(()) => {
                                self.audit_log.push(format!("ssh PASSWORD_AUTH={en}"));
                                self.persist_state();
                                serde_json::json!({ "password_auth": en })
                            }
                            Err(e) => {
                                ok = false;
                                serde_json::json!({ "error": format!("{e:#}") })
                            }
                        }
                    } else {
                        ok = false;
                        serde_json::json!({ "error": "usage: ssh password on|off" })
                    }
                }
                _ => {
                    ok = false;
                    serde_json::json!({ "error": "usage: ssh [status | key ls | key add <pubkey> | key rm <idx> | passwd <new> | password on|off]" })
                }
            },
            ShellBuiltin::Echo { text } => serde_json::Value::String(text),
            ShellBuiltin::Unknown { name, args } => {
                // 1. First check dynamically compiled runnable Hirsel Units (0ms compile execution + pipeable JSON output!)
                if self.repl.units.contains_key(&name) {
                    let res = self.run_hirsel_unit(&name, &args).await;
                    ok = res["ok"].as_bool().unwrap_or(false);
                    if ok && !res["json_out"].is_null() {
                        res["json_out"].clone()
                    } else if ok && parsed.pipeline.is_empty() {
                        if let Some(logs) = res["logs"].as_array().filter(|a| !a.is_empty()) {
                            let lines: Vec<&str> =
                                logs.iter().filter_map(|v| v.as_str()).collect();
                            serde_json::Value::String(lines.join("\n"))
                        } else {
                            res
                        }
                    } else {
                        res
                    }
                // 2. Otherwise check live Hirsel apps in `/data/apps/`
                } else if self.app_registry.get(&name).map(|a| a.editable).unwrap_or(false) {
                    let res = self.run_live_app(&name).await;
                    ok = res["ok"].as_bool().unwrap_or(false);
                    res
                } else {
                    ok = false;
                    serde_json::json!({
                        "error": format!("unknown command `{name}` (type `help`, `repl`, `units`, `apps`, or `hirsel <code>`)")
                    })
                }
            }
        };

        // Support trailing `| ai "<instruction>"` pipeline stage routed to native OS ACP TokenBroker!
        let mut pipe_stages = parsed.pipeline.clone();
        let trailing_ai = pipe_stages
            .last()
            .and_then(|s| s.trim().strip_prefix("ai ").map(|r| r.trim().trim_matches('"').trim_matches('\'').to_string()));
        if trailing_ai.is_some() {
            pipe_stages.pop();
        }

        let (mut final_val, force_json) = if ok && !pipe_stages.is_empty() {
            match shell::apply_pipeline(base_val, &pipe_stages) {
                Ok(v) => v,
                Err(e) => {
                    ok = false;
                    (serde_json::json!({ "error": e }), false)
                }
            }
        } else {
            (base_val, false)
        };

        if ok {
            if let Some(instr) = trailing_ai {
                let ctx_json = final_val.to_string();
                let req = serde_json::json!({
                    "caller": "hirsel-sh:pipe",
                    "tier": "fast",
                    "system": "You are embedded inside Hirsel-OS hirsel-sh. Answer concisely based on the piped structured OS data.",
                    "prompt": format!("{instr}\n\nData:\n{}", &ctx_json[..ctx_json.len().min(6000)]),
                })
                .to_string();
                let raw = self.acp_broker.complete(&req).await.unwrap_or_default();
                let v: serde_json::Value = serde_json::from_str(&raw).unwrap_or_default();
                ok = v["ok"].as_bool().unwrap_or(false);
                final_val = if ok {
                    serde_json::json!({
                        "provider": v["provider"],
                        "model": v["model"],
                        "answer": v["text"],
                    })
                } else {
                    v
                };
            }
        }

        let table = shell::format_table_width(&final_val, force_json, target_cols);
        if !is_clear {
            self.shell_state
                .record_table_block(&prompt_line, final_val.clone(), force_json, ok);
        }
        self.shell_state.last_command = parsed.raw.clone();
        self.shell_state.last_value = final_val.clone();
        self.shell_state.last_table = table.clone();
        self.shell_state.last_ok = ok;

        if self.dev_attached {
            let _ = self.apply_scene().await;
        }

        ShellExecResponse {
            ok,
            command: parsed.raw,
            expanded: parsed.expanded,
            value: final_val,
            table,
            defs_count: self.shell_state.defs.len(),
            repl_active: self.shell_state.repl_active,
            paste_active: self.shell_state.paste_active,
        }
    }

    async fn handle(&mut self, msg: ShellMsg) {
        match msg {
            ShellMsg::WmCommand { cmd, reply } => {
                let trimmed = cmd.trim();
                let effective_cmd: String = if trimmed == "CLOSE_OR_DENY" {
                    if self.places.wm_latest.outbox.status == "staged" {
                        "DENY".to_string()
                    } else if self.places.wm_latest.sas {
                        "CLOSE_SAS".to_string()
                    } else if self.sys_menu_open {
                        self.sys_menu_open = false;
                        let _ = self.apply_scene().await;
                        if let Some(tx) = reply {
                            let _ = tx.send(Ok(self.places.wm_latest.clone()));
                        }
                        return;
                    } else {
                        if let Some(tx) = reply {
                            let _ = tx.send(Ok(self.places.wm_latest.clone()));
                        }
                        return;
                    }
                } else if trimmed == "DENY"
                    && self.sys_menu_open
                    && self.places.wm_latest.outbox.status != "staged"
                {
                    self.sys_menu_open = false;
                    let _ = self.apply_scene().await;
                    if let Some(tx) = reply {
                        let _ = tx.send(Ok(self.places.wm_latest.clone()));
                    }
                    return;
                } else if trimmed == "DENY"
                    && self.places.wm_latest.sas
                    && self.places.wm_latest.outbox.status != "staged"
                {
                    "CLOSE_SAS".to_string()
                } else {
                    trimmed.to_string()
                };

                let was_staged = self.places.wm_latest.outbox.status == "staged";
                let is_toggle_room = effective_cmd == "TOGGLE_ROOM";
                let res = self.places.send_wm(&effective_cmd).await;
                if let Ok(ref st) = res {
                    let locked = st.sas || st.outbox.status == "staged";
                    self.input_locked_flag.store(locked, Ordering::Release);
                    if st.outbox.status == "staged" && !was_staged {
                        self.ceremony_presented_at = Some(std::time::Instant::now());
                    } else if st.outbox.status != "staged" {
                        self.ceremony_presented_at = None;
                    }
                    if locked {
                        self.pointer_op = wm_input::PointerOp::Default;
                    }
                    self.sync_focused_instance_from_plan(st);
                    self.agent_conn_flag.store(st.agent_conn, Ordering::Relaxed);
                    let _ = self
                        .acp_bus
                        .control(if st.capture_allowed { "sas_unlock" } else { "sas_lock" }, "")
                        .await;
                    if effective_cmd == "REVOKE" {
                        let _ = self.acp_bus.control("kill_all", "").await;
                    } else if effective_cmd == "RESTORE" {
                        let _ = self.acp_bus.control("restore", "").await;
                    }
                    if is_toggle_room {
                        self.active_theme = if st.room == "daylight" {
                            "paper".to_string()
                        } else {
                            "darkroom".to_string()
                        };
                    }
                    self.persist_state();
                    if let Err(e) = self.apply_scene().await {
                        error!("apply_scene error: {e:?}");
                    }
                }
                if let Some(tx) = reply {
                    let _ = tx.send(res);
                }
            }
            ShellMsg::GetTheme { reply } => {
                let _ = reply.send(self.active_theme.clone());
            }
            ShellMsg::SetTheme { theme, reply } => {
                let valid = matches!(
                    theme.as_str(),
                    "darkroom" | "paper" | "folio" | "gallery" | "blueprint" | "conservatory"
                );
                if valid {
                    self.active_theme = theme;
                    let want_daylight = matches!(self.active_theme.as_str(), "paper" | "folio" | "gallery");
                    if (want_daylight && self.places.wm_latest.room != "daylight")
                        || (!want_daylight && self.places.wm_latest.room == "daylight")
                    {
                        let _ = self.places.send_wm("TOGGLE_ROOM").await;
                    }
                    self.persist_state();
                    let _ = self.apply_scene().await;
                }
                let _ = reply.send(self.active_theme.clone());
            }
            ShellMsg::GetSettings { reply } => {
                let _ = reply.send(self.settings.clone());
            }
            ShellMsg::UpdateSettings { payload, reply } => {
                if let Some(v) = payload["wifi_enabled"].as_bool() {
                    self.settings.wifi_enabled = v;
                }
                if let Some(ssid) = payload["wifi_ssid"].as_str() {
                    let clean = ssid.trim().to_string();
                    self.settings.wifi_ssid = clean.clone();
                    if !clean.is_empty() && !self.settings.wifi_saved.contains(&clean) {
                        self.settings.wifi_saved.push(clean);
                    }
                }
                if let Some(sec) = payload["wifi_security"].as_str() {
                    if matches!(sec, "WPA3-SAE" | "WPA2-PSK" | "Open") {
                        self.settings.wifi_security = sec.to_string();
                    }
                }
                if let Some(pass) = payload["wifi_passphrase"].as_str() {
                    if !pass.is_empty() {
                        // Store length metadata ONLY (write-only; never echo or persist plaintext!)
                        self.settings.wifi_passphrase_len = pass.len();
                    }
                }
                if let Some(mode) = payload["net_mode"].as_str() {
                    if matches!(mode, "dhcp" | "static") {
                        self.settings.net_mode = mode.to_string();
                    }
                }
                if let Some(d1) = payload["dns_primary"].as_str() {
                    if !d1.trim().is_empty() {
                        self.settings.dns_primary = d1.trim().to_string();
                    }
                }
                if let Some(d2) = payload["dns_secondary"].as_str() {
                    if !d2.trim().is_empty() {
                        self.settings.dns_secondary = d2.trim().to_string();
                    }
                }
                let mut scale_changed = false;
                if let Some(pct) = payload["ui_scale_pct"].as_u64() {
                    let clamped = (pct as u32).clamp(100, 200);
                    if clamped != self.settings.ui_scale_pct {
                        self.settings.ui_scale_pct = clamped;
                        scale_changed = true;
                    }
                }
                self.settings.phys_w = self.phys_w;
                self.settings.phys_h = self.phys_h;
                self.persist_settings();
                if scale_changed {
                    let scale = (self.settings.ui_scale_pct as f32) / 100.0;
                    let lw = ((self.phys_w as f32) / scale).round().max(480.0) as u32;
                    let lh = ((self.phys_h as f32) / scale).round().max(360.0) as u32;
                    let _ = self.flatland.set_scale(&self.ui_root_transform, &fmath::VecF { x: scale, y: scale });
                    if self.places.send_wm(&format!("RESIZE {lw} {lh}")).await.is_ok() {
                        let _ = self.apply_scene().await;
                    }
                }
                let _ = reply.send(self.settings.clone());
            }
            ShellMsg::ToggleSettingsUi => {
                self.settings.settings_open_seq = self.settings.settings_open_seq.wrapping_add(1);
            }
            ShellMsg::GetState { reply } => {
                let _ = reply.send(self.places.wm_latest.clone());
            }
            ShellMsg::GetAudit { reply } => {
                let _ = reply.send(self.audit_log.clone());
            }
            ShellMsg::GetBoard { reply } => {
                let _ = reply.send(self.places.board_latest.clone());
            }
            ShellMsg::GetInk { reply } => {
                let _ = reply.send(self.ink_strokes.clone());
            }
            ShellMsg::AddInk { stroke, reply } => {
                self.ink_strokes.push(stroke);
                if self.ink_strokes.len() > 200 {
                    self.ink_strokes.remove(0);
                }
                self.persist_ink();
                let _ = reply.send(self.ink_strokes.clone());
            }
            ShellMsg::ListVms { reply } => {
                let mut vms = vec![serde_json::json!({
                    "name": "vm-dev",
                    "ready": self.vm_ready || self.vm_client.as_ref().map(|v| v.is_ready()).unwrap_or(false),
                    "disk": "/data/vm-dev.img (64 MiB sparse)",
                    "net": "zero-/svc virtio-net -> pipe -> FIDL egress_gw.cm"
                })];
                for (name, v) in &self.extra_vms {
                    vms.push(serde_json::json!({
                        "name": name,
                        "ready": v.is_ready(),
                        "disk": format!("/data/{name}.img (64 MiB sparse)"),
                        "net": "zero-/svc virtio-net -> pipe -> FIDL egress_gw.cm"
                    }));
                }
                let _ = reply.send(serde_json::json!({ "vms": vms }));
            }
            ShellMsg::SpawnNamedVm { name, reply } => {
                let clean: String = name.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect();
                if clean.is_empty() || clean == "vm-dev" || self.extra_vms.contains_key(&clean) {
                    let _ = reply.send(Ok(serde_json::json!({"ok": true, "name": clean, "already_running": true})));
                } else {
                    let (ev_tx, mut ev_rx) = unbounded::<VmEvent>();
                    let eg = self.egress.clone();
                    let conn_flag = Arc::clone(&self.agent_conn_flag);
                    let holder: Arc<Mutex<Option<Arc<VmClient>>>> = Arc::new(Mutex::new(None));
                    let holder_bg = Arc::clone(&holder);
                    fasync::Task::local(async move {
                        while let Some(ev) = ev_rx.next().await {
                            if let VmEvent::EgressReq { id, raw_http } = ev {
                                let allowed = conn_flag.load(Ordering::Relaxed);
                                let eg2 = eg.clone();
                                let vm_opt = holder_bg.lock().ok().and_then(|g| g.clone());
                                fasync::Task::local(async move {
                                    let first = raw_http.lines().next().unwrap_or("");
                                    let mut parts = first.split_whitespace();
                                    let method = parts.next().unwrap_or("GET");
                                    let path = parts.next().unwrap_or("/");
                                    let body = raw_http.split("\r\n\r\n").nth(1).unwrap_or("").trim();
                                    let (sl, jb) = if !allowed {
                                        ("403 Forbidden", r#"{"allowed":false,"reason":"caretaker_connection_revoked"}"#.to_string())
                                    } else if method == "GET" && path == "/health" {
                                        match egress_health(&eg2).await {
                                            Ok(v) => ("200 OK", v.to_string()),
                                            Err(e) => ("502 Bad Gateway", serde_json::json!({"error": format!("{e:#}")}).to_string()),
                                        }
                                    } else if method == "POST" && path == "/proxy" {
                                        match egress_proxy(&eg2, body).await {
                                            Ok((200, v)) => ("200 OK", v.to_string()),
                                            Ok((403, v)) => ("403 Forbidden", v.to_string()),
                                            Ok((_, v)) => ("502 Bad Gateway", v.to_string()),
                                            Err(e) => ("502 Bad Gateway", serde_json::json!({"error": format!("{e:#}")}).to_string()),
                                        }
                                    } else {
                                        ("404 Not Found", r#"{"error":"not_found"}"#.to_string())
                                    };
                                    let resp = format!("HTTP/1.1 {sl}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{jb}", jb.len());
                                    if let Some(vm) = vm_opt {
                                        let _ = vm.send_egress_res(id, resp.as_bytes()).await;
                                    }
                                }).detach();
                            }
                        }
                    }).detach();
                    match VmClient::spawn_named(&clean, ev_tx).await {
                        Ok(vm) => {
                            let arc_vm = Arc::new(vm);
                            if let Ok(mut h) = holder.lock() { *h = Some(Arc::clone(&arc_vm)); }
                            self.extra_vms.insert(clean.clone(), arc_vm);
                            let _ = reply.send(Ok(serde_json::json!({"ok": true, "name": clean, "spawned": true})));
                        }
                        Err(e) => {
                            let _ = reply.send(Err(e));
                        }
                    }
                }
            }
            ShellMsg::ExecNamedVm { name, cmd, reply } => {
                let target = if name == "vm-dev" {
                    self.vm_client.clone()
                } else {
                    self.extra_vms.get(&name).cloned()
                };
                let res = match target {
                    Some(vm) => vm.exec(&cmd).await,
                    None => Err(anyhow::anyhow!("VM `{name}` not found")),
                };
                let _ = reply.send(res);
            }
            ShellMsg::BoardOp { payload, reply } => {
                let op = payload["op"].as_str().unwrap_or("put");
                let res = match op {
                    "move" => {
                        let id = payload["id"].as_str().unwrap_or("");
                        let x = payload["x"].as_u64().unwrap_or(24);
                        let y = payload["y"].as_u64().unwrap_or(24);
                        self.places.board_move_card(id, x, y).await
                    }
                    "delete" => {
                        let id = payload["id"].as_str().unwrap_or("");
                        self.places.board_delete_card(id).await
                    }
                    "link" => {
                        let from = payload["from"].as_str().unwrap_or("");
                        let to = payload["to"].as_str().unwrap_or("");
                        let label = payload["label"].as_str().unwrap_or("link");
                        self.places.board_link_cards(from, to, label).await
                    }
                    "camera" => {
                        let cx = payload["cx"].as_u64().unwrap_or(0);
                        let cy = payload["cy"].as_u64().unwrap_or(0);
                        let zoom = payload["zoom_pct"].as_u64().unwrap_or(100);
                        self.places.board_set_camera(cx, cy, zoom).await
                    }
                    _ => {
                        let id = payload["id"].as_str().unwrap_or("card-1");
                        let kind = payload["kind"].as_str().unwrap_or("note");
                        let tone = payload["tone"].as_str().or_else(|| payload["color"].as_str()).unwrap_or("ochre");
                        let title = payload["title"].as_str().unwrap_or("Figment Card");
                        let body = payload["body"].as_str().or_else(|| payload["sub"].as_str()).unwrap_or("Persisted on Fxfs");
                        let x = payload["x"].as_u64().unwrap_or(24);
                        let y = payload["y"].as_u64().unwrap_or(300);
                        let w = payload["w"].as_u64().unwrap_or(248);
                        let h = payload["h"].as_u64().unwrap_or(98);
                        self.places.board_put_card(id, kind, tone, x, y, w, h, title, body).await
                    }
                };
                let _ = reply.send(res);
            }
            ShellMsg::AgentRun { goal, reply } => {
                // Full autonomous pure-Hirsel Agent loop:
                //   hirsel-agent -> hirsel-js -> Linux vm-dev -> hirsel-board -> Protected Outbox Ceremony!
                let mut trace = Vec::<serde_json::Value>::new();
                let run_res: Result<serde_json::Value> = async {
                    // Step 0: Check if a live LLM key is sealed in egress_gw.cm (real HTTPS TLS 1.3!)
                    let llm_opt = try_live_llm_plan(&self.egress, &goal).await;
                    let llm_mode = llm_opt.as_ref().map(|(m, _)| m.as_str()).unwrap_or("deterministic_offline").to_string();

                    let step1 = self.places.send_agent(&format!("GOAL\t{}", goal.replace(['\t', '\n'], " "))).await?;
                    trace.push(step1.clone());

                    // Step 1: Run js_eval in zero-ambient hirsel-js
                    let js_code = step1["next_tool"]["code"].as_str().unwrap_or("return 91;");
                    let js_out = if let Some(ref mut js) = self.js_client {
                        let v = js.eval(js_code).await?;
                        v["value"].as_str().unwrap_or("ok").to_string()
                    } else {
                        "js_unavailable".to_string()
                    };
                    let step2 = self.places.send_agent(&format!("JS_OK\t{js_out}")).await?;
                    trace.push(step2.clone());

                    // Step 2: Run vm_exec inside real Tier-2 Linux 6.1.102 AMD-SVM MicroVM
                    let vm_cmd = step2["next_tool"]["cmd"].as_str().unwrap_or("uname -sr && nproc");
                    let vm_out = match self.run_dev_exec(vm_cmd.to_string()).await {
                        Ok(r) => r.stdout.replace('\n', " "),
                        Err(e) => format!("vm_err:{e}"),
                    };
                    let step3 = self.places.send_agent(&format!("VM_OK\t{vm_out}")).await?;
                    trace.push(step3.clone());

                    // Step 3: Publish verified Agent Report card onto pure-Hirsel hirsel-board (Fxfs persisted!)
                    let card_tool = &step3["next_tool"];
                    let cid = card_tool["id"].as_str().unwrap_or("agent-run-1");
                    let ckind = card_tool["kind"].as_str().unwrap_or("agent");
                    let ctone = card_tool["tone"].as_str().unwrap_or("iris");
                    let ctitle = card_tool["title"].as_str().unwrap_or("Agent Report");
                    let cbody = card_tool["body"].as_str().unwrap_or("done");
                    let _ = self.places.board_put_card(cid, ckind, ctone, 304, 300, 248, 98, ctitle, cbody).await?;
                    let _ = self.places.board_link_cards("wm", cid, "agent").await;
                    let _ = self.places.board_link_cards("vmdev", cid, "inspected").await;

                    let step4 = self.places.send_agent("CARD_OK").await?;
                    trace.push(step4.clone());

                    // Step 4: Stage agent's proposed external mutation into Protected Outbox Ceremony!
                    let st_tool = &step4["next_tool"];
                    let eff = StagedHttpEffect {
                        host: st_tool["host"].as_str().unwrap_or("127.0.0.1").to_string(),
                        port: st_tool["port"].as_u64().unwrap_or(7780) as u16,
                        scheme: "http".to_string(),
                        path: st_tool["path"].as_str().unwrap_or("/_hirsel/echo-target").to_string(),
                        method: st_tool["method"].as_str().unwrap_or("POST").to_string(),
                    };
                    let cost = st_tool["cost_micros"].as_u64().unwrap_or(150_000);
                    let summary = st_tool["summary"].as_str().unwrap_or("POST_/agent-report").replace(' ', "_");
                    let id = self.next_effect_id;
                    self.next_effect_id += 1;
                    let mut digest: u64 = 0x5A17_0000u64 ^ (id * 0x9E37_79B9);
                    for b in eff.host.bytes().chain(eff.path.bytes()) {
                        digest = digest.wrapping_mul(33) ^ (b as u64);
                    }
                    let wm_st = self.places.send_wm(&format!("STAGE {id} {digest} {cost} {} {summary}", eff.host)).await?;
                    if wm_st.outbox.status == "staged" {
                        self.pending_effect = Some(eff);
                    }
                    let _ = self.apply_scene().await;

                    Ok(serde_json::json!({
                        "ok": true,
                        "llm_mode": llm_mode,
                        "llm_summary": llm_opt.map(|(_, t)| t),
                        "phase": step4["phase"],
                        "ceremony_staged": wm_st.outbox.status == "staged",
                        "js_result": js_out,
                        "vm_result": vm_out,
                        "card_id": cid,
                        "wm_state": wm_st,
                        "trace_steps": trace.len()
                    }))
                }.await;
                let _ = reply.send(run_res);
            }
            ShellMsg::WebNavigate { url, reply } => {
                // Multi-origin isolation: if origin changes, spawn a brand-new isolated fuchsia.web.Context!
                let new_origin = extract_origin(&url);
                let origin_changed = new_origin != self.untrusted_origin || self.untrusted_web.is_none();
                let res: Result<serde_json::Value> = async {
                    if !self.places.wm_latest.layout.web.is_some() {
                        let _ = self.places.send_wm("TOGGLE_WEB").await?;
                    }
                    if origin_changed {
                        // Release old untrusted viewport cleanly before spawning fresh OS-isolated Context
                        if let Some(old_web) = self.untrusted_web.take() {
                            self.release_web_viewport(old_web);
                        }
                        self.untrusted_origin = new_origin.clone();
                        self.launch_web_context("web_untrusted", &url).await?;
                    } else if let Some(ref web) = self.untrusted_web {
                        let _ = web._nav.load_url(&url, fweb::LoadUrlParams::default()).await;
                    }
                    let _ = self.apply_scene().await;
                    Ok(serde_json::json!({
                        "ok": true,
                        "url": url,
                        "origin": new_origin,
                        "spawned_fresh_context": origin_changed
                    }))
                }.await;
                let _ = reply.send(res);
            }
            ShellMsg::SetClientDiag { info } => {
                self.client_diag = info;
            }
            ShellMsg::GetClientDiag { reply } => {
                let _ = reply.send(self.client_diag.clone());
            }
            ShellMsg::VmStatus { reply } => {
                let ready = self.vm_ready
                    || self.vm_client.as_ref().map(|v| v.is_ready()).unwrap_or(false);
                let _ = reply.send(ready);
            }
            ShellMsg::VmIncoming(ev) => match ev {
                VmEvent::Log(line) => {
                    self.push_dev_log(line);
                    if self.dev_attached {
                        let _ = self.apply_scene().await;
                    }
                }
                VmEvent::Ready => {
                    self.vm_ready = true;
                    info!("Tier-2 Linux 6.1.102 vm-dev MicroVM READY on /dev/hvc0!");
                    self.push_dev_log("[hirsel-shell] Linux 6.1.102 vm-dev READY (2 vCPUs, /dev/hvc0 + /mnt/data)".into());
                    if self.dev_attached {
                        let _ = self.apply_scene().await;
                    }
                }
                VmEvent::EgressReq { .. } => {}
            },
            ShellMsg::DevExec { cmd, reply } => {
                let res = self.run_dev_exec(cmd).await;
                if let Some(tx) = reply {
                    let _ = tx.send(res);
                }
            }
            ShellMsg::JsEval { code, reply } => {
                // Inject read-only live OS snapshot into `hirsel-js` whenever code references `os.`!
                let full_code = if code.contains("os.") {
                    let _ = self.collect_activity().await;
                    let (tree, _) = self.build_tree_and_stdin();
                    let app_keys: Vec<String> = tree["apps"]
                        .as_object()
                        .map(|m| m.keys().cloned().collect())
                        .unwrap_or_default();
                    let apps_arr = serde_json::to_string(&app_keys).unwrap_or_else(|_| "[]".to_string());
                    let preamble = format!(
                        "var __os_tree = {}; var __os_apps = {}; var os = {{ tree: function() {{ return __os_tree; }}, windows: function() {{ return __os_tree.windows; }}, elements: function() {{ return __os_tree.visible_elements; }}, apps: function() {{ return __os_apps; }}, activity: function() {{ return __os_tree.apps.activity; }}, shell: function() {{ return __os_tree.apps.shell; }}, figments: function() {{ return __os_tree.apps.figments; }}, settings: function() {{ return __os_tree.apps.settings; }}, display: function() {{ return __os_tree.display; }}, security: function() {{ return __os_tree.security; }} }}; ",
                        tree, apps_arr
                    );
                    format!("{preamble}{code}")
                } else {
                    code
                };
                let res = match self.js_client.as_mut() {
                    Some(js) => js.eval(&full_code).await,
                    None => Err(anyhow::anyhow!("hirsel-js sandbox not available")),
                };
                let _ = reply.send(res);
            }
            ShellMsg::ClipSet { domain, text, reply } => {
                let mut tag: u64 = 1469598103934665603;
                for b in text.as_bytes() {
                    tag ^= *b as u64;
                    tag = tag.wrapping_mul(1099511628211);
                }
                if tag == 0 {
                    tag = 1;
                }
                // Authorize via pure-Hirsel `hirsel-wm` BEFORE writing clipboard bytes!
                let res = self.places.send_wm(&format!("CLIP_COPY {domain} {tag}")).await;
                if let Ok(ref plan) = res {
                    if plan.capture_allowed {
                        self.clipboards.insert(domain.clone(), text);
                    }
                    let _ = self.apply_scene().await;
                }
                let _ = reply.send(res);
            }
            ShellMsg::PowerboxPaste { from, to, reply } => {
                let prev_transfers = self.places.wm_latest.powerbox_transfers;
                let res = self.places.send_wm(&format!("POWERBOX_PASTE {from} {to}")).await;
                match res {
                    Ok(plan) => {
                        let authorized = plan.powerbox_transfers > prev_transfers;
                        let mut delivered = false;
                        let mut delivered_bytes = 0usize;
                        if authorized {
                            if let Some(text) = self.clipboards.get(&from).cloned() {
                                delivered_bytes = text.len();
                                self.clipboards.insert(to.clone(), text.clone());
                                if to == "vm_dev" && self.vm_ready {
                                    let b64 = vm_client::b64_encode(text.as_bytes());
                                    let cmd = format!(
                                        "printf '%s' '{b64}' | base64 -d > /mnt/data/powerbox_paste.txt && sync && echo POWERBOX_WRITTEN"
                                    );
                                    if let Ok(r) = self.run_dev_exec(cmd).await {
                                        delivered = r.exit_code == 0;
                                    }
                                } else {
                                    delivered = true;
                                }
                                if delivered {
                                    self.powerbox_toast = format!("{from} -> {to} ({delivered_bytes}B)");
                                }
                            }
                        }
                        let _ = self.apply_scene().await;
                        let _ = reply.send(Ok(serde_json::json!({
                            "authorized": authorized,
                            "delivered": delivered,
                            "bytes": delivered_bytes,
                            "powerbox_transfers": plan.powerbox_transfers,
                            "state": plan,
                        })));
                    }
                    Err(e) => {
                        let _ = reply.send(Err(e));
                    }
                }
            }
            ShellMsg::StageEffect { effect, cost_micros, summary, reply } => {
                let id = self.next_effect_id;
                self.next_effect_id += 1;
                let mut digest: u64 = 0x5A17_0000u64 ^ (id * 0x9E37_79B9);
                for b in effect.host.bytes().chain(effect.path.bytes()) {
                    digest = digest.wrapping_mul(33) ^ (b as u64);
                }
                let safe_summary = summary.replace(' ', "_");
                let cmd = format!(
                    "STAGE {id} {digest} {cost_micros} {} {}",
                    effect.host, safe_summary
                );
                let res = self.places.send_wm(&cmd).await;
                if let Ok(ref st) = res {
                    if st.outbox.status == "staged" {
                        self.pending_effect = Some(effect);
                        self.ceremony_presented_at = Some(std::time::Instant::now());
                        self.input_locked_flag.store(true, Ordering::Release);
                        self.pointer_op = wm_input::PointerOp::Default;
                    }
                    let _ = self.apply_scene().await;
                }
                if let Some(tx) = reply {
                    let _ = tx.send(res);
                }
            }
            ShellMsg::ApprovePending { reply } => {
                let outbox = self.places.wm_latest.outbox.clone();
                let cmd = format!("APPROVE {} {}", outbox.id, outbox.digest);
                let res = self.places.send_wm(&cmd).await;
                match res {
                    Ok(plan) => {
                        let mut exec_info = serde_json::json!(null);
                        if plan.outbox.status == "approved" {
                            if let Some(eff) = self.pending_effect.take() {
                                let proxy_req = serde_json::json!({
                                    "host": eff.host,
                                    "port": eff.port,
                                    "scheme": eff.scheme,
                                    "method": eff.method,
                                    "path": eff.path,
                                    "body": ""
                                })
                                .to_string();
                                match egress_proxy(&self.egress, &proxy_req).await {
                                    Ok((gw_status, gw_val)) => {
                                        let http_status = gw_val["http_status"].as_u64().unwrap_or(gw_status as u64);
                                        let body = gw_val["body"].as_str().unwrap_or("").to_string();
                                        let entry = format!(
                                            "effect#{} APPROVED & EXECUTED via egress_gw.cm (FIDL) {} {}:{}{} -> HTTP {}",
                                            outbox.id, eff.method, eff.host, eff.port, eff.path, http_status
                                        );
                                        self.audit_log.push(entry);
                                        let _ = self.places.send_agent("CEREMONY_OK\t1").await;
                                        exec_info = serde_json::json!({
                                            "executed": true,
                                            "gateway": "egress_gw.cm",
                                            "transport": "fidl",
                                            "http_status": http_status,
                                            "secret_injected": gw_val["secret_injected"],
                                            "body": body,
                                        });
                                    }
                                    Err(e) => {
                                        let entry = format!("effect#{} APPROVED exec_err={e:#}", outbox.id);
                                        self.audit_log.push(entry);
                                        exec_info = serde_json::json!({
                                            "executed": false,
                                            "error": format!("{e:#}"),
                                        });
                                    }
                                }
                            }
                            self.persist_state();
                        }
                        let _ = self.apply_scene().await;
                        if let Some(tx) = reply {
                            let _ = tx.send(Ok(serde_json::json!({
                                "state": plan,
                                "execution": exec_info,
                            })));
                        }
                    }
                    Err(e) => {
                        if let Some(tx) = reply {
                            let _ = tx.send(Err(e));
                        }
                    }
                }
            }
            ShellMsg::PowerAction { action } => {
                self.sys_menu_open = false;
                self.persist_state();
                self.powerbox_toast = if action == "reboot" {
                    "Restarting safely...".to_string()
                } else {
                    "Shutting down safely...".to_string()
                };
                let _ = self.apply_scene().await;
                let shutdown_action = if action == "reboot" {
                    fpower::ShutdownAction::Reboot
                } else {
                    fpower::ShutdownAction::Poweroff
                };
                info!("Requesting graceful system power action: {action}");
                fasync::Task::local(async move {
                    // Brief pause so Flatland presents the toast & Fxfs flushes persisted state.
                    fasync::Timer::new(std::time::Duration::from_millis(180)).await;
                    match connect_to_protocol::<fpower::AdminMarker>() {
                        Ok(admin) => {
                            let opts = fpower::ShutdownOptions {
                                action: Some(shutdown_action),
                                reasons: Some(vec![fpower::ShutdownReason::UserRequest]),
                                ..Default::default()
                            };
                            match admin.shutdown(&opts).await {
                                Ok(Ok(())) => info!("Power Admin.Shutdown({action}) accepted"),
                                Ok(Err(st)) => error!("Power Admin.Shutdown({action}) returned status {st}"),
                                Err(e) => error!("Power Admin.Shutdown({action}) FIDL error: {e:?}"),
                            }
                        }
                        Err(e) => error!("Failed to connect to fuchsia.hardware.power.statecontrol.Admin: {e:?}"),
                    }
                })
                .detach();
            }
            ShellMsg::MouseClick { x, y } => {
                let scale = (self.settings.ui_scale_pct as f32) / 100.0;
                let x = x / scale;
                let y = y / scale;
                let plan = self.places.wm_latest.clone();
                // 1. If ceremony or SAS is active, handle clicks inside the modal buttons ONLY!
                if let Some(ref cr) = plan.layout.ceremony {
                    let rx = x - cr.x as f32;
                    let ry = y - cr.y as f32;
                    let by = (cr.h as f32) - 62.0;
                    if ry >= by && ry <= by + 40.0 {
                        if rx >= 18.0 && rx <= 262.0 {
                            if plan.outbox.status == "staged" {
                                let _ = self.tx.unbounded_send(ShellMsg::ApprovePending { reply: None });
                            } else {
                                let _ = self.tx.unbounded_send(ShellMsg::DevKeyEnter);
                            }
                            return;
                        } else if rx >= 276.0 && rx <= 542.0 {
                            let cmd = if plan.outbox.status == "staged" { "DENY" } else { "CLOSE_SAS" };
                            let _ = self.tx.unbounded_send(ShellMsg::WmCommand {
                                cmd: cmd.into(),
                                reply: None,
                            });
                            return;
                        }
                    }
                    return;
                }
                // 1b. If macOS-style System Menu dropdown is open, handle menu item or dismiss!
                if self.sys_menu_open {
                    if let Some(action) = painter::system_menu_hit(x, y) {
                        self.sys_menu_open = false;
                        match action {
                            painter::SysMenuAction::Settings => {
                                let _ = self.tx.unbounded_send(ShellMsg::ToggleSettingsUi);
                            }
                            painter::SysMenuAction::Activity => {
                                let _ = self.tx.unbounded_send(ShellMsg::WmCommand {
                                    cmd: "TOGGLE_ACTIVITY".into(),
                                    reply: None,
                                });
                                let _ = self.tx.unbounded_send(ShellMsg::ActivityTick);
                            }
                            painter::SysMenuAction::Shell => {
                                let _ = self.tx.unbounded_send(ShellMsg::WmCommand {
                                    cmd: "TOGGLE_DEV".into(),
                                    reply: None,
                                });
                            }
                            painter::SysMenuAction::Restart => {
                                let _ = self.tx.unbounded_send(ShellMsg::PowerAction {
                                    action: "reboot",
                                });
                            }
                            painter::SysMenuAction::Shutdown => {
                                let _ = self.tx.unbounded_send(ShellMsg::PowerAction {
                                    action: "poweroff",
                                });
                            }
                        }
                        let _ = self.apply_scene().await;
                        return;
                    }
                    // Clicking `hirsel` pill again or anywhere outside closes the menu
                    self.sys_menu_open = false;
                    let _ = self.apply_scene().await;
                    if x >= 10.0 && x < 88.0 && y < TOP_BAR_H as f32 {
                        return;
                    }
                    if y >= TOP_BAR_H as f32 {
                        return;
                    }
                }
                // 2. Floating Top Bar capsule pill clicks (y < TOP_BAR_H)
                if y < TOP_BAR_H as f32 {
                    if x >= 10.0 && x < 88.0 {
                        self.sys_menu_open = !self.sys_menu_open;
                        let _ = self.apply_scene().await;
                        return;
                    }
                    for p in script::top_bar_left_pills() {
                        if x >= p.x as f32 && x < (p.x + p.w) as f32 {
                            let _ = self.tx.unbounded_send(ShellMsg::WmCommand {
                                cmd: p.action.to_string(),
                                reply: None,
                            });
                            if p.id == "pill-activity" {
                                let _ = self.tx.unbounded_send(ShellMsg::ActivityTick);
                            }
                            return;
                        }
                    }
                    if let Some(ws_num) = painter::top_bar_ws_hit(x, y) {
                        let _ = self.tx.unbounded_send(ShellMsg::WmCommand {
                            cmd: format!("WS_SWITCH {ws_num}"),
                            reply: None,
                        });
                        return;
                    }
                    if x >= (plan.w as f32) - 62.0 {
                        let _ = self.tx.unbounded_send(ShellMsg::ToggleSettingsUi);
                    } else if x >= (plan.w as f32) - 180.0 && x < (plan.w as f32) - 62.0 {
                        let cmd = if plan.agent_conn { "REVOKE" } else { "RESTORE" };
                        let _ = self.tx.unbounded_send(ShellMsg::WmCommand {
                            cmd: cmd.into(),
                            reply: None,
                        });
                    }
                    return;
                }
                // 2a. Column Tab Bar clicks (`plan.tab_bars`) -> SELECT_TAB <col> <idx>
                for tb in &plan.tab_bars {
                    if x >= tb.x as f32
                        && x < (tb.x + tb.w) as f32
                        && y >= tb.y as f32
                        && y < (tb.y + tb.h) as f32
                    {
                        if let Some(idx) =
                            painter::tab_bar_hit_index(x - tb.x as f32, tb.w, tb.tabs.len())
                        {
                            let _ = self.tx.unbounded_send(ShellMsg::WmCommand {
                                cmd: format!("SELECT_TAB {} {}", tb.col, idx),
                                reply: None,
                            });
                        }
                        return;
                    }
                }

                // 2b. Topmost Floating Windows (outer-edge resize grab, widget clicks, titlebar drag/fullscreen, focus)
                let mut floating_wins: Vec<places_client::PlacedWinJson> = plan
                    .windows
                    .iter()
                    .filter(|w| w.visible && w.layer == "floating" && w.w > 0 && w.h > 0)
                    .cloned()
                    .collect();
                floating_wins.sort_by_key(|w| std::cmp::Reverse(w.z));
                for fw in &floating_wins {
                    let edges = wm_input::hit_floating_resize_edges(
                        x,
                        y,
                        fw.x as f32,
                        fw.y as f32,
                        fw.w as f32,
                        fw.h as f32,
                    );
                    if edges.any() {
                        let _ = self.places.send_wm(&format!("FOCUS {}", fw.id)).await;
                        self.sync_focused_instance_from_plan(&self.places.wm_latest.clone());
                        self.pointer_op = wm_input::PointerOp::ResizeFloating {
                            win_id: fw.id.clone(),
                            edges,
                            start_x: x,
                            start_y: y,
                            orig_x: fw.x as i32,
                            orig_y: fw.y as i32,
                            orig_w: fw.w as i32,
                            orig_h: fw.h as i32,
                            cur_x: fw.x as i32,
                            cur_y: fw.y as i32,
                            cur_w: fw.w as i32,
                            cur_h: fw.h as i32,
                        };
                        let _ = self.apply_scene().await;
                        return;
                    }
                    if x >= fw.x as f32
                        && x < (fw.x + fw.w) as f32
                        && y >= fw.y as f32
                        && y < (fw.y + fw.h) as f32
                    {
                        // Check interactive `ui@1` hitboxes belonging to this floating window first!
                        if let Some(hb) = self
                            .ui_hitboxes
                            .iter()
                            .rev()
                            .find(|h| h.instance_id == fw.id && h.contains(x, y))
                            .cloned()
                        {
                            self.handle_ui_hitbox_click(hb, x).await;
                            return;
                        }
                        let title_h = match fw.id.as_str() {
                            "vm_dev" | "activity" => 32.0,
                            "web_untrusted" => WEB_BAR_H as f32,
                            _ => 26.0,
                        };
                        let ry = y - fw.y as f32;
                        let _ = self.places.send_wm(&format!("FOCUS {}", fw.id)).await;
                        self.sync_focused_instance_from_plan(&self.places.wm_latest.clone());
                        if ry < title_h {
                            if self.check_title_double_click(&fw.id, x, y) {
                                let _ = self.tx.unbounded_send(ShellMsg::WmCommand {
                                    cmd: format!("TOGGLE_FULLSCREEN {}", fw.id),
                                    reply: None,
                                });
                            } else {
                                self.pointer_op = wm_input::PointerOp::MoveFloating {
                                    win_id: fw.id.clone(),
                                    start_x: x,
                                    start_y: y,
                                    orig_x: fw.x as i32,
                                    orig_y: fw.y as i32,
                                    orig_w: fw.w as u32,
                                    orig_h: fw.h as u32,
                                    cur_x: fw.x as i32,
                                    cur_y: fw.y as i32,
                                    moved: false,
                                };
                            }
                        } else {
                            self.last_title_click = None;
                            if fw.id == "activity" && ry >= 132.0 {
                                let row_idx = ((ry - 132.0) / 22.0) as usize;
                                self.activity.select_index(row_idx);
                            }
                        }
                        let _ = self.apply_scene().await;
                        return;
                    }
                }

                // 2c. Click inside any tiled/fullscreen Flatland `ui@1` instance interactive widget hitbox!
                if let Some(hb) = self.ui_hitboxes.iter().rev().find(|h| h.contains(x, y)).cloned() {
                    self.handle_ui_hitbox_click(hb, x).await;
                    return;
                }

                // 3. Click inside any visible tiled/fullscreen window -> focus (+ titlebar double-click fullscreen)
                let mut normal_wins: Vec<places_client::PlacedWinJson> = plan
                    .windows
                    .iter()
                    .filter(|w| w.visible && w.layer != "floating" && w.w > 0 && w.h > 0)
                    .cloned()
                    .collect();
                normal_wins.sort_by_key(|w| std::cmp::Reverse(w.z));
                for w in &normal_wins {
                    if x >= w.x as f32
                        && x < (w.x + w.w) as f32
                        && y >= w.y as f32
                        && y < (w.y + w.h) as f32
                    {
                        let ry = y - w.y as f32;
                        let title_h = match w.id.as_str() {
                            "vm_dev" | "activity" => 32.0,
                            "web_untrusted" => WEB_BAR_H as f32,
                            "figments" => 0.0,
                            _ => 26.0,
                        };
                        if title_h > 0.0 && ry < title_h {
                            if self.check_title_double_click(&w.id, x, y) {
                                let _ = self.tx.unbounded_send(ShellMsg::WmCommand {
                                    cmd: format!("TOGGLE_FULLSCREEN {}", w.id),
                                    reply: None,
                                });
                                return;
                            }
                        } else {
                            self.last_title_click = None;
                            if w.id == "activity" && ry >= 132.0 {
                                let row_idx = ((ry - 132.0) / 22.0) as usize;
                                self.activity.select_index(row_idx);
                            }
                        }
                        let _ = self.tx.unbounded_send(ShellMsg::WmCommand {
                            cmd: format!("FOCUS {}", w.id),
                            reply: None,
                        });
                        return;
                    }
                }
                self.last_title_click = None;
            }
            ShellMsg::MouseMove { x, y } => {
                if !self.pointer_op.is_active() {
                    return;
                }
                let plan = &self.places.wm_latest;
                if plan.sas || plan.outbox.status == "staged" {
                    self.pointer_op = wm_input::PointerOp::Default;
                    return;
                }
                let scale = (self.settings.ui_scale_pct as f32) / 100.0;
                let lx = x / scale;
                let ly = y / scale;
                self.pointer_op.update_motion(
                    lx,
                    ly,
                    TOP_BAR_H as i32,
                    plan.w as i32,
                    plan.h as i32,
                );
                let _ = self.apply_scene().await;
            }
            ShellMsg::MouseUp { x, y } => {
                if !self.pointer_op.is_active() {
                    return;
                }
                let scale = (self.settings.ui_scale_pct as f32) / 100.0;
                let lx = x / scale;
                let ly = y / scale;
                let plan = self.places.wm_latest.clone();
                self.pointer_op.update_motion(
                    lx,
                    ly,
                    TOP_BAR_H as i32,
                    plan.w as i32,
                    plan.h as i32,
                );
                let op = std::mem::replace(&mut self.pointer_op, wm_input::PointerOp::Default);
                if !(plan.sas || plan.outbox.status == "staged") {
                    self.commit_pointer_op(op).await;
                } else {
                    let _ = self.apply_scene().await;
                }
            }
            ShellMsg::MouseExit => {
                if !self.pointer_op.is_active() {
                    return;
                }
                let locked = self.places.wm_latest.sas
                    || self.places.wm_latest.outbox.status == "staged";
                let op = std::mem::replace(&mut self.pointer_op, wm_input::PointerOp::Default);
                if !locked {
                    // Scenic clears mouse latch before zero-button release over child Chromium views,
                    // delivering EXITED instead of a release sample — commit the last valid rect cleanly!
                    self.commit_pointer_op(op).await;
                } else {
                    let _ = self.apply_scene().await;
                }
            }
            ShellMsg::SasCycleHost => {
                if self.places.wm_latest.sas && self.places.wm_latest.outbox.status != "staged" {
                    self.sas_host_idx = (self.sas_host_idx + 1) % SAS_HOSTS.len();
                    self.sas_status.clear();
                    let _ = self.apply_scene().await;
                }
            }
            ShellMsg::DevKeyChar(ch) => {
                // Never leak keystrokes into shell or instances while an Approval Ceremony is staged!
                if self.places.wm_latest.outbox.status == "staged" {
                    return;
                }
                if self.places.wm_latest.sas {
                    if self.sas_secret_input.len() < 128 {
                        self.sas_secret_input.push(ch);
                        let _ = self.apply_scene().await;
                    }
                } else if let Some(ref inst_id) = self.focused_instance.clone()
                    && let Some(inst) = self.instances.get_mut(inst_id)
                    && let Some(field) = inst.focused_field.clone()
                {
                    let draft = inst.input_drafts.entry(field).or_default();
                    if draft.len() < 512 {
                        draft.push(ch);
                        let _ = self.apply_scene().await;
                    }
                } else if self.places.wm_latest.focused == "vm_dev" && self.shell_state.input.len() < 160 {
                    self.shell_state.input.push(ch);
                    if self.dev_attached {
                        let _ = self.apply_scene().await;
                    }
                } else if self.places.wm_latest.focused == "activity" {
                    match ch {
                        'r' | 'R' => {
                            let _ = self.collect_activity().await;
                            let _ = self.run_live_app("activity").await;
                            let _ = self.apply_scene().await;
                        }
                        's' | 'S' => {
                            self.activity.cycle_sort();
                            let _ = self.apply_scene().await;
                        }
                        'k' | 'K' => {
                            if let Some(p) = self.activity.selected_process().cloned() {
                                if p.restartable {
                                    let _ = self.restart_place(&p.name).await;
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            ShellMsg::DevKeyBackspace => {
                if self.places.wm_latest.outbox.status == "staged" {
                    return;
                }
                if self.places.wm_latest.sas {
                    self.sas_secret_input.pop();
                    let _ = self.apply_scene().await;
                } else if let Some(ref inst_id) = self.focused_instance.clone()
                    && let Some(inst) = self.instances.get_mut(inst_id)
                    && let Some(field) = inst.focused_field.clone()
                {
                    if let Some(draft) = inst.input_drafts.get_mut(&field) {
                        draft.pop();
                        let _ = self.apply_scene().await;
                    }
                } else if self.places.wm_latest.focused == "vm_dev" {
                    self.shell_state.input.pop();
                    if self.dev_attached {
                        let _ = self.apply_scene().await;
                    }
                }
            }
            ShellMsg::DevKeyEnter => {
                if self.places.wm_latest.outbox.status == "staged" {
                    // 750ms arming delay on keyboard Enter so an in-flight Enter keystroke
                    // cannot accidentally approve a freshly popped Approval Ceremony!
                    let armed = self
                        .ceremony_presented_at
                        .map(|t| t.elapsed() >= std::time::Duration::from_millis(750))
                        .unwrap_or(true);
                    if armed {
                        let _ = self.tx.unbounded_send(ShellMsg::ApprovePending { reply: None });
                    }
                } else if self.places.wm_latest.sas && !self.sas_secret_input.is_empty() {
                    let host = SAS_HOSTS[self.sas_host_idx % SAS_HOSTS.len()];
                    let secret = std::mem::take(&mut self.sas_secret_input);
                    match egress_store_secret(&self.egress, host, &secret, true).await {
                        Ok((200, _)) => {
                            self.sas_status = format!("SEALED OK -> {host} (egress_gw.cm FIDL)");
                        }
                        Ok((code, _)) => {
                            self.sas_status = format!("SEAL FAILED HTTP {code}");
                        }
                        Err(e) => {
                            self.sas_status = format!("SEAL FIDL ERR: {e}");
                        }
                    }
                    let _ = self.apply_scene().await;
                } else if let Some(ref inst_id) = self.focused_instance.clone()
                    && let Some(inst) = self.instances.get(inst_id).cloned()
                    && let Some(field) = inst.focused_field.clone()
                {
                    let val = inst.input_drafts.get(&field).cloned().unwrap_or_default();
                    let action = inst.focused_action.as_deref().unwrap_or("submit");
                    let _ = self.dispatch_instance_event(inst_id, action, &field, &val).await;
                } else if self.places.wm_latest.focused == "vm_dev" && !self.shell_state.input.trim().is_empty() {
                    let cmd = std::mem::take(&mut self.shell_state.input);
                    let _ = self.exec_shell_cmd(&cmd).await;
                }
            }
            ShellMsg::KeyUp => {
                if self.places.wm_latest.focused == "vm_dev" {
                    self.shell_state.history_up();
                    if self.dev_attached {
                        let _ = self.apply_scene().await;
                    }
                } else if self.places.wm_latest.focused == "activity" {
                    self.activity.select_delta(-1);
                    if self.activity_attached {
                        let _ = self.apply_scene().await;
                    }
                }
            }
            ShellMsg::KeyDown => {
                if self.places.wm_latest.focused == "vm_dev" {
                    self.shell_state.history_down();
                    if self.dev_attached {
                        let _ = self.apply_scene().await;
                    }
                } else if self.places.wm_latest.focused == "activity" {
                    self.activity.select_delta(1);
                    if self.activity_attached {
                        let _ = self.apply_scene().await;
                    }
                }
            }
            ShellMsg::GetActivity { reply } => {
                let snap = self.collect_activity().await;
                let _ = reply.send(snap);
            }
            ShellMsg::ActivityTick => {
                if self.activity_attached || self.places.wm_latest.layout.activity.is_some() {
                    let _ = self.collect_activity().await;
                    let _ = self.run_live_app("activity").await;
                    let _ = self.apply_scene().await;
                }
            }
            ShellMsg::ActivityRestart { name, reply } => {
                let res = self.restart_place(&name).await;
                if let Some(tx) = reply {
                    let _ = tx.send(res);
                }
            }
            ShellMsg::ShellGet { reply } => {
                let _ = reply.send(serde_json::json!({
                    "defs": self.shell_state.defs,
                    "history": self.shell_state.history,
                    "output_lines": self.shell_state.output_lines,
                    "last_command": self.shell_state.last_command,
                    "last_value": self.shell_state.last_value,
                    "last_table": self.shell_state.last_table,
                    "last_ok": self.shell_state.last_ok,
                    "vm_ready": self.vm_ready,
                }));
            }
            ShellMsg::ShellExec { cmd, cols, reply } => {
                let res = self.exec_shell_cmd_with_cols(&cmd, cols).await;
                if let Some(tx) = reply {
                    let _ = tx.send(res);
                }
            }
            ShellMsg::GetOsTree { reply } => {
                let _ = self.collect_activity().await;
                let (tree, _) = self.build_tree_and_stdin();
                let _ = reply.send(tree);
            }
            ShellMsg::HirselEval { source, check_only, reply } => {
                let res = self.run_hirsel(&source, check_only, None).await;
                let _ = reply.send(res);
            }
            ShellMsg::AppsList { reply } => {
                let _ = reply.send(serde_json::json!({
                    "apps": self.app_registry.summary_list(),
                    "hirsel_eval_ready": self.eval_client.is_some(),
                }));
            }
            ShellMsg::AppGet { name, reply } => {
                let _ = self.collect_activity().await;
                let rec_opt = self.app_registry.get(&name).cloned();
                let resp = rec_opt.map(|rec| {
                    let live_state = match rec.name.as_str() {
                        "activity" => serde_json::json!({
                            "telemetry": self.activity.latest,
                            "live_view": self.app_registry.activity_view,
                        }),
                        "shell" => serde_json::json!({
                            "defs": self.shell_state.defs,
                            "history_len": self.shell_state.history.len(),
                            "last_command": self.shell_state.last_command,
                        }),
                        "hirsel-wm" => serde_json::to_value(&self.places.wm_latest).unwrap_or_default(),
                        "hirsel-board" => serde_json::to_value(&self.places.board_latest).unwrap_or_default(),
                        _ => serde_json::json!({ "cards": self.places.board_latest.cards.len() }),
                    };
                    serde_json::json!({
                        "name": rec.name,
                        "title": rec.title,
                        "kind": rec.kind,
                        "editable": rec.editable,
                        "rev": rec.rev,
                        "source": rec.source,
                        "revisions": rec.revisions,
                        "last_logs": rec.last_logs,
                        "last_error": rec.last_error,
                        "live_state": live_state,
                    })
                });
                let _ = reply.send(resp);
            }
            ShellMsg::AppUpdate { name, source, note, reply } => {
                let res = self.update_live_app(&name, source, &note).await;
                let _ = reply.send(res);
            }
            ShellMsg::AppRollback { name, reply } => {
                let res = self.rollback_live_app(&name).await;
                let _ = reply.send(res);
            }
            ShellMsg::AppRun { name, reply } => {
                let res = self.run_live_app(&name).await;
                let _ = reply.send(res);
            }
            ShellMsg::McpRpc { request_json, reply } => {
                let res = self.handle_mcp_rpc(&request_json).await;
                let _ = reply.send(res);
            }
            ShellMsg::ReplGet { reply } => {
                let _ = reply.send(self.repl.state_json());
            }
            ShellMsg::ReplEval { line, reply } => {
                let res = self.eval_repl_line(&line).await;
                if self.dev_attached {
                    let _ = self.apply_scene().await;
                }
                let _ = reply.send(res);
            }
            ShellMsg::UnitsList { reply } => {
                let _ = reply.send(serde_json::json!({ "units": self.repl.summary_rows() }));
            }
            ShellMsg::UnitCompile { name, source, reply } => {
                let res = self.compile_hirsel_unit(&name, &source).await;
                if self.dev_attached {
                    let _ = self.apply_scene().await;
                }
                let _ = reply.send(res);
            }
            ShellMsg::UnitRun { name, args, reply } => {
                let res = self.run_hirsel_unit(&name, &args).await;
                let _ = reply.send(res);
            }
            ShellMsg::UnitDrop { name, reply } => {
                let res = self.drop_hirsel_unit(&name).await;
                let _ = reply.send(res);
            }
            ShellMsg::InstancesList { reply } => {
                let _ = reply.send(self.instances.to_json_list());
            }
            ShellMsg::InstanceSpawn { unit, args, target, reply } => {
                let rt = instances::RenderTarget::parse(&target)
                    .unwrap_or(instances::RenderTarget::Flatland);
                let res = self.spawn_instance(&unit, &args, rt).await;
                let _ = reply.send(res);
            }
            ShellMsg::InstanceEvent { id, event, field, value, reply } => {
                let res = self.dispatch_instance_event(&id, &event, &field, &value).await;
                let _ = reply.send(res);
            }
            ShellMsg::InstanceMove { id, target, reply } => {
                let res = match instances::RenderTarget::parse(&target) {
                    Some(rt) => self.move_instance(&id, rt).await,
                    None => serde_json::json!({ "ok": false, "error": "invalid target (use flatland or figments)" }),
                };
                let _ = reply.send(res);
            }
            ShellMsg::InstanceClose { id, reply } => {
                let res = self.close_instance(&id).await;
                let _ = reply.send(res);
            }
            ShellMsg::Which { name, reply } => {
                let _ = reply.send(self.which_command(&name));
            }
            ShellMsg::GetDevices { mode, reply } => {
                let out = match hw::collect_device_tree().await {
                    Ok(nodes) => match mode.as_str() {
                        "pci" => hw::pci_rows(&nodes),
                        "usb" => hw::usb_rows(&nodes),
                        "unbound" => hw::unbound_rows(&nodes),
                        _ => serde_json::json!({
                            "ok": true,
                            "arch": std::env::consts::ARCH,
                            "total_nodes": nodes.len(),
                            "pci": hw::pci_rows(&nodes),
                            "usb": hw::usb_rows(&nodes),
                            "unbound": hw::unbound_rows(&nodes),
                            "nodes": nodes,
                        }),
                    },
                    Err(e) => serde_json::json!({ "ok": false, "error": format!("{e:#}") }),
                };
                let _ = reply.send(out);
            }
            ShellMsg::SshStatus { reply } => {
                let v = self
                    .ssh_state
                    .lock()
                    .map(|s| serde_json::json!({ "status": s.status_json(), "keys": s.keys_json() }))
                    .unwrap_or_else(|_| serde_json::json!({ "error": "ssh state lock" }));
                let _ = reply.send(v);
            }
            ShellMsg::SshAddKey { key, reply } => {
                let res = self
                    .ssh_state
                    .lock()
                    .map_err(|_| anyhow::anyhow!("ssh state lock"))
                    .and_then(|mut s| s.add_authorized_key(&key));
                let v = match res {
                    Ok(k) => {
                        self.audit_log.push(format!("ssh KEY ADD {} {}", k.fingerprint, k.comment));
                        self.persist_state();
                        serde_json::json!({ "ok": true, "fingerprint": k.fingerprint, "comment": k.comment })
                    }
                    Err(e) => serde_json::json!({ "ok": false, "error": format!("{e:#}") }),
                };
                let _ = reply.send(v);
            }
            ShellMsg::AuditEvent { entry } => {
                self.audit_log.push(entry);
                if self.audit_log.len() > 256 {
                    let excess = self.audit_log.len() - 256;
                    self.audit_log.drain(0..excess);
                }
                self.persist_state();
            }
            ShellMsg::SetFigmentsUiTree { tree } => {
                self.figments_ui_tree = tree;
            }
            ShellMsg::ChildViewRef { domain, view_ref } => {
                info!("Received Flatland ChildViewRef for `{domain}`");
                if domain == "figments" {
                    if let Some(ref mut fig) = self.figments_web {
                        fig.view_ref = Some(view_ref);
                    }
                } else if let Some(ref mut web) = self.untrusted_web {
                    web.view_ref = Some(view_ref);
                }
                self.apply_focus(&self.places.wm_latest);
            }
            ShellMsg::BrowserViewRef { surface_id, view_ref } => {
                info!("Received Flatland BrowserViewRef for `{surface_id}`");
                if let Some(bs) = self.browser_surfaces.get_mut(&surface_id) {
                    bs.view_ref = Some(view_ref);
                }
                self.apply_focus(&self.places.wm_latest);
            }
            ShellMsg::NextFrameBegin(credits) => {
                self.present_credits = self.present_credits.saturating_add(credits);
                if self.scene_dirty && self.present_credits > 0 {
                    if let Err(e) = self.apply_scene().await {
                        error!("apply_scene on NextFrameBegin error: {e:?}");
                    }
                }
            }
            ShellMsg::Relayout { width, height } => {
                self.phys_w = width;
                self.phys_h = height;
                self.settings.phys_w = width;
                self.settings.phys_h = height;
                let scale = (self.settings.ui_scale_pct as f32) / 100.0;
                let lw = ((width as f32) / scale).round().max(480.0) as u32;
                let lh = ((height as f32) / scale).round().max(360.0) as u32;
                let _ = self.flatland.set_scale(&self.ui_root_transform, &fmath::VecF { x: scale, y: scale });
                if self.places.send_wm(&format!("RESIZE {lw} {lh}")).await.is_ok() {
                    let _ = self.apply_scene().await;
                }
            }
        }
    }

    async fn handle_ui_hitbox_click(&mut self, hb: flatland_ui::UiHitBox, x: f32) {
        let id = hb.instance_id.clone();
        self.focused_instance = Some(id.clone());
        let _ = self.places.send_wm(&format!("FOCUS {id}")).await;
        match hb.kind {
            flatland_ui::UiHitKind::Button { action } => {
                let val = self
                    .instances
                    .get(&id)
                    .and_then(|inst| inst.input_drafts.values().next().cloned())
                    .unwrap_or_default();
                let _ = self.dispatch_instance_event(&id, &action, "", &val).await;
            }
            flatland_ui::UiHitKind::Input { field, action } => {
                if let Some(inst) = self.instances.get_mut(&id) {
                    inst.focused_field = Some(field);
                    inst.focused_action = Some(action);
                }
                let _ = self.apply_scene().await;
            }
            flatland_ui::UiHitKind::Toggle { action, next_checked } => {
                let val = if next_checked { "true" } else { "false" };
                let _ = self.dispatch_instance_event(&id, &action, "", val).await;
            }
            flatland_ui::UiHitKind::Slider { action, min, max } => {
                let ratio = ((x - hb.x as f32) / (hb.w.max(1) as f32)).clamp(0.0, 1.0);
                let v = min + ((max - min) as f32 * ratio).round() as u64;
                let _ = self.dispatch_instance_event(&id, &action, "", &v.to_string()).await;
            }
            flatland_ui::UiHitKind::ToggleFloat => {
                let _ = self.places.send_wm(&format!("TOGGLE_FLOAT {id}")).await;
                if let Some(inst) = self.instances.get_mut(&id) {
                    inst.wm_floating = !inst.wm_floating;
                }
                let _ = self.instances.save();
                let _ = self.apply_scene().await;
            }
            flatland_ui::UiHitKind::MoveToFigments => {
                let _ = self.move_instance(&id, instances::RenderTarget::Figments).await;
            }
            flatland_ui::UiHitKind::CloseInstance => {
                let _ = self.close_instance(&id).await;
            }
        }
    }

    async fn commit_pointer_op(&mut self, op: wm_input::PointerOp) {
        match op {
            wm_input::PointerOp::Default => {}
            wm_input::PointerOp::MoveFloating {
                win_id,
                orig_w,
                orig_h,
                cur_x,
                cur_y,
                moved,
                ..
            } => {
                if moved {
                    let xs = cur_x.max(0).to_string();
                    let ys = cur_y.max(TOP_BAR_H as i32).to_string();
                    let ws = orig_w.max(200).to_string();
                    let hs = orig_h.max(140).to_string();
                    let _ = self.places.send_wm2(&["FLOAT_SET", &win_id, &xs, &ys, &ws, &hs]).await;
                }
                let _ = self.apply_scene().await;
            }
            wm_input::PointerOp::ResizeFloating {
                win_id,
                cur_x,
                cur_y,
                cur_w,
                cur_h,
                ..
            } => {
                let xs = cur_x.max(0).to_string();
                let ys = cur_y.max(TOP_BAR_H as i32).to_string();
                let ws = cur_w.max(200).to_string();
                let hs = cur_h.max(140).to_string();
                let _ = self.places.send_wm2(&["FLOAT_SET", &win_id, &xs, &ys, &ws, &hs]).await;
                let _ = self.apply_scene().await;
            }
        }
    }
}

fn spawn_mouse_listener(mouse_source: fptr::MouseSourceProxy, tx: UnboundedSender<ShellMsg>) {
    fasync::Task::local(async move {
        let mut was_pressed = false;
        let mut transform: [f32; 9] = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        loop {
            match mouse_source.watch().await {
                Ok(events) => {
                    let mut coalesced_move: Option<(f32, f32)> = None;
                    for e in events {
                        if let Some(vp) = e.view_parameters {
                            transform = vp.viewport_to_view_transform;
                        }
                        if let Some(si) = e.stream_info {
                            if si.status == fptr::MouseViewStatus::Exited {
                                if was_pressed {
                                    was_pressed = false;
                                    coalesced_move = None;
                                    let _ = tx.unbounded_send(ShellMsg::MouseExit);
                                }
                            }
                        }
                        if let Some(fptr::MousePointerSample {
                            position_in_viewport: Some([px, py]),
                            pressed_buttons,
                            ..
                        }) = e.pointer_sample
                        {
                            let vx = transform[0] * px + transform[3] * py + transform[6];
                            let vy = transform[1] * px + transform[4] * py + transform[7];
                            let is_pressed =
                                pressed_buttons.as_ref().map(|b| !b.is_empty()).unwrap_or(false);
                            if is_pressed && !was_pressed {
                                coalesced_move = None;
                                let _ = tx.unbounded_send(ShellMsg::MouseClick { x: vx, y: vy });
                            } else if is_pressed && was_pressed {
                                coalesced_move = Some((vx, vy));
                            } else if !is_pressed && was_pressed {
                                coalesced_move = None;
                                let _ = tx.unbounded_send(ShellMsg::MouseUp { x: vx, y: vy });
                            }
                            was_pressed = is_pressed;
                        }
                    }
                    if let Some((mx, my)) = coalesced_move {
                        let _ = tx.unbounded_send(ShellMsg::MouseMove { x: mx, y: my });
                    }
                }
                Err(_) => break,
            }
        }
    })
    .detach();
}

fn spawn_keyboard_listener(
    view_ref: fviews::ViewRef,
    tx: UnboundedSender<ShellMsg>,
    input_locked_flag: Arc<AtomicBool>,
) {
    fasync::Task::local(async move {
        let keyboard = match connect_to_protocol::<finput3::KeyboardMarker>() {
            Ok(k) => k,
            Err(e) => {
                warn!("Keyboard protocol unavailable: {e:?}");
                return;
            }
        };
        let (client_end, mut stream) =
            fidl::endpoints::create_request_stream::<finput3::KeyboardListenerMarker>();
        if let Err(e) = keyboard.add_listener(view_ref, client_end).await {
            warn!("Keyboard.add_listener failed: {e:?}");
            return;
        }
        info!("Registered root KeyboardListener for Hirsel-OS global hotkeys, tiling/floating WM, SAS, and vm-dev typing");
        let mut tracker = wm_input::ModifierTracker::default();
        while let Some(Ok(finput3::KeyboardListenerRequest::OnKeyEvent { event, responder })) =
            stream.next().await
        {
            tracker.update(&event);
            let mut handled = finput3::KeyEventStatus::NotHandled;
            let is_pressed = event.type_ == Some(finput3::KeyEventType::Pressed);
            if is_pressed {
                let is_locked = input_locked_flag.load(Ordering::Acquire);
                if let Some(action) =
                    wm_input::classify_global_shortcut(&tracker, &event, false, is_locked)
                {
                    match action {
                        wm_input::GlobalKeyAction::WmCmd(cmd) => {
                            let _ = tx.unbounded_send(ShellMsg::WmCommand { cmd, reply: None });
                        }
                        wm_input::GlobalKeyAction::ToggleActivity => {
                            let _ = tx.unbounded_send(ShellMsg::WmCommand {
                                cmd: "TOGGLE_ACTIVITY".into(),
                                reply: None,
                            });
                            let _ = tx.unbounded_send(ShellMsg::ActivityTick);
                        }
                        wm_input::GlobalKeyAction::StageDemoEffect => {
                            let _ = tx.unbounded_send(ShellMsg::StageEffect {
                                effect: StagedHttpEffect {
                                    host: "127.0.0.1".into(),
                                    port: 7780,
                                    scheme: "http".into(),
                                    path: "/_hirsel/echo-target".into(),
                                    method: "POST".into(),
                                },
                                cost_micros: 250_000,
                                summary: "POST_/repos/Ascending-AI/figments/pulls".into(),
                                reply: None,
                            });
                        }
                    }
                    handled = finput3::KeyEventStatus::Handled;
                } else {
                    match event.key {
                        Some(finput::Key::Up) => {
                            let _ = tx.unbounded_send(ShellMsg::KeyUp);
                            handled = finput3::KeyEventStatus::Handled;
                        }
                        Some(finput::Key::Down) => {
                            let _ = tx.unbounded_send(ShellMsg::KeyDown);
                            handled = finput3::KeyEventStatus::Handled;
                        }
                        Some(finput::Key::Enter) | Some(finput::Key::KeypadEnter) => {
                            let _ = tx.unbounded_send(ShellMsg::DevKeyEnter);
                            handled = finput3::KeyEventStatus::Handled;
                        }
                        Some(finput::Key::Escape) => {
                            let _ = tx.unbounded_send(ShellMsg::WmCommand {
                                cmd: "CLOSE_OR_DENY".into(),
                                reply: None,
                            });
                            handled = finput3::KeyEventStatus::Handled;
                        }
                        Some(finput::Key::Backspace) => {
                            let _ = tx.unbounded_send(ShellMsg::DevKeyBackspace);
                            handled = finput3::KeyEventStatus::Handled;
                        }
                        Some(finput::Key::Tab) => {
                            let _ = tx.unbounded_send(ShellMsg::SasCycleHost);
                            handled = finput3::KeyEventStatus::Handled;
                        }
                        _ => {
                            if let Some(finput3::KeyMeaning::Codepoint(cp)) = event.key_meaning {
                                if let Some(ch) = char::from_u32(cp) {
                                    if !ch.is_control() {
                                        let _ = tx.unbounded_send(ShellMsg::DevKeyChar(ch));
                                        handled = finput3::KeyEventStatus::Handled;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            let _ = responder.send(handled);
        }
    })
    .detach();
}

fn spawn_http_server(
    port: u16,
    role: HttpRole,
    session_token: String,
    egress: fegress::GatewayProxy,
    acp_bus: facp::BusProxy,
    acp_broker: facp::TokenBrokerProxy,
    tx: UnboundedSender<ShellMsg>,
    diag: Arc<Mutex<Vec<String>>>,
    web_apps: Arc<Mutex<HashMap<String, String>>>,
) {
    fasync::Task::local(async move {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port);
        let listener = match fasync::net::TcpListener::bind(&addr) {
            Ok(l) => {
                info!("Hirsel-OS HTTP listener on 0.0.0.0:{port}");
                l
            }
            Err(e) => {
                error!("Failed to bind HTTP server on port {port}: {e:?}");
                return;
            }
        };
        let mut incoming = listener.accept_stream();
        while let Some(conn) = incoming.next().await {
            if let Ok((stream, _peer)) = conn {
                let tx_conn = tx.clone();
                let diag_conn = diag.clone();
                let tok = session_token.clone();
                let eg = egress.clone();
                let ab = acp_bus.clone();
                let tk = acp_broker.clone();
                let wa = web_apps.clone();
                fasync::Task::local(async move {
                    let _ = handle_http_conn(stream, role, &tok, eg, ab, tk, tx_conn, diag_conn, wa).await;
                })
                .detach();
            }
        }
    })
    .detach();
}

async fn handle_acp_ws(
    stream: fasync::net::TcpStream,
    ws_key: &str,
    acp_bus: facp::BusProxy,
) -> Result<()> {
    let accept = acp_bridge::ws_accept_key(ws_key);
    let handshake = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    let (mut tcp_r, tcp_w) = stream.split();
    let tcp_w = Arc::new(futures::lock::Mutex::new(tcp_w));
    {
        let mut w = tcp_w.lock().await;
        w.write_all(handshake.as_bytes()).await?;
        w.flush().await?;
    }

    // Subscribe to live ACP session/update notifications from hirsel_acp.cm
    let (ev_local, ev_remote) = zx::Socket::create_stream();
    let _ = acp_bus.open_stream("", ev_remote).await;
    let tcp_w_ev = Arc::clone(&tcp_w);
    fasync::Task::local(async move {
        let mut ev_reader = futures::io::BufReader::new(fasync::Socket::from_socket(ev_local));
        let mut line = String::new();
        loop {
            line.clear();
            match futures::AsyncBufReadExt::read_line(&mut ev_reader, &mut line).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let frame = acp_bridge::ws_encode_text_frame(line.trim());
                    let mut w = tcp_w_ev.lock().await;
                    if w.write_all(&frame).await.is_err() {
                        break;
                    }
                    let _ = w.flush().await;
                }
            }
        }
    })
    .detach();

    let mut rx_buf = Vec::<u8>::new();
    let mut chunk = [0u8; 4096];
    loop {
        match tcp_r.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                rx_buf.extend_from_slice(&chunk[..n]);
                while let Some(frame) = acp_bridge::ws_try_decode_frame(&mut rx_buf) {
                    match frame {
                        acp_bridge::WsFrame::Text(txt) => {
                            let resp = acp_bus.rpc(&txt).await.unwrap_or_else(|e| {
                                serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": null,
                                    "error": { "code": -32000, "message": format!("{e}") }
                                })
                                .to_string()
                            });
                            let out = acp_bridge::ws_encode_text_frame(&resp);
                            let mut w = tcp_w.lock().await;
                            if w.write_all(&out).await.is_err() {
                                return Ok(());
                            }
                            let _ = w.flush().await;
                        }
                        acp_bridge::WsFrame::Ping(p) => {
                            let pong = acp_bridge::ws_encode_pong(&p);
                            let mut w = tcp_w.lock().await;
                            let _ = w.write_all(&pong).await;
                            let _ = w.flush().await;
                        }
                        acp_bridge::WsFrame::Close => return Ok(()),
                        acp_bridge::WsFrame::Ignore => {}
                    }
                }
            }
        }
    }
    Ok(())
}

async fn handle_http_conn(
    mut stream: fasync::net::TcpStream,
    role: HttpRole,
    session_token: &str,
    egress: fegress::GatewayProxy,
    acp_bus: facp::BusProxy,
    acp_broker: facp::TokenBrokerProxy,
    tx: UnboundedSender<ShellMsg>,
    diag: Arc<Mutex<Vec<String>>>,
    web_apps: Arc<Mutex<HashMap<String, String>>>,
) -> Result<()> {
    let mut raw_req = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let mut header_end: Option<usize> = None;
    let mut content_len: usize = 0;
    loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        raw_req.extend_from_slice(&tmp[..n]);
        if header_end.is_none()
            && let Some(pos) = raw_req.windows(4).position(|w| w == b"\r\n\r\n")
        {
            header_end = Some(pos + 4);
            let hdr_str = String::from_utf8_lossy(&raw_req[..pos]);
            for line in hdr_str.lines() {
                if let Some((k, v)) = line.split_once(':')
                    && k.trim().eq_ignore_ascii_case("content-length")
                {
                    content_len = v.trim().parse::<usize>().unwrap_or(0).min(256 * 1024);
                }
            }
        }
        if let Some(hend) = header_end {
            if raw_req.len() >= hend + content_len {
                break;
            }
        }
        if raw_req.len() >= 262144 {
            break;
        }
    }
    if raw_req.is_empty() {
        return Ok(());
    }
    let req = String::from_utf8_lossy(&raw_req);
    let mut lines = req.lines();
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let path = parts.next().unwrap_or("/");
    let header_block = req.split("\r\n\r\n").next().unwrap_or("");
    let raw_body = req.split("\r\n\r\n").nth(1).unwrap_or("");
    let body = raw_body.trim();

    // Delegate ALL static `/assets/*` requests (fonts, themes.css, figments-canvas.js, hirsel-ui.js)
    // to the isolated pure-Hirsel `hirsel-assets` (`std.http` + `std.assets`) Place on 127.0.0.1:7713!
    if (method == "GET" || method == "HEAD") && path.starts_with("/assets/") {
        if let Err(e) = assets_client::proxy_asset_request(method, path, header_block, &mut stream).await {
            warn!("hirsel-assets proxy error for {path}: {e:#}");
            let msg = "asset place unavailable";
            let resp = format!(
                "HTTP/1.1 503 Service Unavailable\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{msg}",
                msg.len()
            );
            stream.write_all(resp.as_bytes()).await?;
            stream.flush().await?;
        }
        return Ok(());
    }

    // Isolated Untrusted Web Server (:7712): ZERO privileged /_hirsel/* routes!
    if role == HttpRole::UntrustedWeb {
        let (status, content_type, payload) = match (method, path) {
            ("GET", "/") | ("GET", "/untrusted") => (
                "200 OK",
                "text/html; charset=utf-8",
                web_content::UNTRUSTED_WEB_HTML.to_string(),
            ),
            ("GET", p) if p.starts_with("/app/") => {
                let slug = p.trim_start_matches("/app/").split('?').next().unwrap_or("live");
                let doc = web_apps.lock().ok().and_then(|m| m.get(slug).cloned());
                match doc {
                    Some(html) => ("200 OK", "text/html; charset=utf-8", html),
                    None => ("404 Not Found", "text/plain", format!("no live web app `{slug}`")),
                }
            }
            ("POST", "/_untrusted/spoof-focus") => {
                let (otx, orx) = oneshot::channel();
                let _ = tx.unbounded_send(ShellMsg::WmCommand {
                    cmd: "CLIENT_FOCUS web_untrusted".to_string(),
                    reply: Some(otx),
                });
                match orx.await {
                    Ok(Ok(st)) => (
                        "200 OK",
                        "application/json",
                        serde_json::json!({
                            "focused": st.focused,
                            "capture_allowed": st.capture_allowed
                        })
                        .to_string(),
                    ),
                    _ => ("500 Internal Server Error", "application/json", r#"{"error":"spoof"}"#.into()),
                }
            }
            _ => ("404 Not Found", "application/json", r#"{"error":"isolated_untrusted_origin"}"#.to_string()),
        };
        let resp = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        );
        stream.write_all(resp.as_bytes()).await?;
        stream.flush().await?;
        return Ok(());
    }

    // Host Control API (:7780): reject browser cross-origin requests (`Origin` or `Sec-Fetch-Site`)
    // so untrusted web pages in Chromium can NEVER drive host-side control routes!
    if role == HttpRole::HostControl {
        let has_browser_origin = header_block.lines().any(|l| {
            if let Some((k, _)) = l.split_once(':') {
                let kl = k.trim();
                kl.eq_ignore_ascii_case("origin") || kl.eq_ignore_ascii_case("sec-fetch-site")
            } else {
                false
            }
        });
        if has_browser_origin {
            let err_body = r#"{"error":"browser_origin_blocked_on_host_control"}"#;
            let resp = format!(
                "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{err_body}",
                err_body.len()
            );
            stream.write_all(resp.as_bytes()).await?;
            stream.flush().await?;
            return Ok(());
        }
    }

    // Figments Web Server (:7711): require per-boot 128-bit capability nonce on all POST /_hirsel/* mutations!
    if role == HttpRole::Figments && method == "POST" && path.starts_with("/_hirsel/") {
        let supplied = header_block
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                if k.trim().eq_ignore_ascii_case("x-hirsel-token") {
                    Some(v.trim())
                } else {
                    None
                }
            })
            .unwrap_or("");
        if supplied != session_token {
            let err_body = r#"{"error":"missing_or_invalid_hirsel_token"}"#;
            let resp = format!(
                "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{err_body}",
                err_body.len()
            );
            stream.write_all(resp.as_bytes()).await?;
            stream.flush().await?;
            return Ok(());
        }
    }

    // Native ACP WebSocket upgrade on Control API (:7780) & Figments (:7711)
    if method == "GET" && path == "/_hirsel/acp" {
        if let Some(ws_key) = header_block.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            if k.trim().eq_ignore_ascii_case("sec-websocket-key") {
                Some(v.trim().to_string())
            } else {
                None
            }
        }) {
            return handle_acp_ws(stream, &ws_key, acp_bus).await;
        }
    }

    let (status, content_type, payload): (&str, &str, String) = match (method, path) {
        ("GET", "/_hirsel/acp") | ("GET", "/_hirsel/acp/providers") => {
            match acp_bus.list_providers().await {
                Ok(raw) => ("200 OK", "application/json", raw),
                Err(e) => ("503 Service Unavailable", "application/json", serde_json::json!({ "error": format!("{e}") }).to_string()),
            }
        }
        ("POST", "/_hirsel/acp/rpc") => match acp_bus.rpc(body).await {
            Ok(raw) => ("200 OK", "application/json", raw),
            Err(e) => ("503 Service Unavailable", "application/json", serde_json::json!({ "error": format!("{e}") }).to_string()),
        },
        ("POST", "/_hirsel/acp/complete") => match acp_broker.complete(body).await {
            Ok(raw) => ("200 OK", "application/json", raw),
            Err(e) => ("503 Service Unavailable", "application/json", serde_json::json!({ "error": format!("{e}") }).to_string()),
        },
        ("GET", "/_hirsel/acp/usage") => match acp_broker.usage().await {
            Ok(raw) => ("200 OK", "application/json", raw),
            Err(e) => ("503 Service Unavailable", "application/json", serde_json::json!({ "error": format!("{e}") }).to_string()),
        },
        ("POST", "/_hirsel/acp/config") => match acp_bus.control("set_config", body).await {
            Ok(raw) => ("200 OK", "application/json", raw),
            Err(e) => ("503 Service Unavailable", "application/json", serde_json::json!({ "error": format!("{e}") }).to_string()),
        },
        ("POST", p) if p.starts_with("/_hirsel/acp/providers/") && p.ends_with("/boot") => {
            let name = p
                .trim_start_matches("/_hirsel/acp/providers/")
                .trim_end_matches("/boot");
            match acp_bus.control("vm_boot", name).await {
                Ok(raw) => ("200 OK", "application/json", raw),
                Err(e) => ("503 Service Unavailable", "application/json", serde_json::json!({ "error": format!("{e}") }).to_string()),
            }
        }
        ("POST", p) if p.starts_with("/_hirsel/acp/providers/") && p.ends_with("/stop") => {
            let name = p
                .trim_start_matches("/_hirsel/acp/providers/")
                .trim_end_matches("/stop");
            match acp_bus.control("vm_stop", name).await {
                Ok(raw) => ("200 OK", "application/json", raw),
                Err(e) => ("503 Service Unavailable", "application/json", serde_json::json!({ "error": format!("{e}") }).to_string()),
            }
        }
        ("GET", "/_hirsel/mcp") => (
            "200 OK",
            "application/json",
            serde_json::json!({
                "server": "hirsel-os-mcp",
                "transport": "streamable-http",
                "endpoint": "/_hirsel/mcp",
                "tools": acp_bridge::mcp_tools_schema(),
                "resources": acp_bridge::mcp_resources_schema(),
            })
            .to_string(),
        ),
        ("POST", "/_hirsel/mcp") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::McpRpc {
                request_json: body.to_string(),
                reply: otx,
            });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"mcp"}"#.into()),
            }
        }
        ("GET", "/_hirsel/repl") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::ReplGet { reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"repl"}"#.into()),
            }
        }
        ("POST", "/_hirsel/repl") => {
            let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
            let line = parsed
                .as_ref()
                .and_then(|v| v["line"].as_str().or_else(|| v["code"].as_str()))
                .unwrap_or(body)
                .to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::ReplEval { line, reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("GET", "/_hirsel/units") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::UnitsList { reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"units"}"#.into()),
            }
        }
        ("GET", "/_hirsel/ssh") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::SshStatus { reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"ssh"}"#.into()),
            }
        }
        ("POST", "/_hirsel/ssh/keys") => {
            let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
            let key = parsed
                .as_ref()
                .and_then(|v| v["key"].as_str())
                .unwrap_or(body)
                .trim()
                .to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::SshAddKey { key, reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("POST", "/_hirsel/wm/split") => {
            let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
            let cmd = parsed
                .as_ref()
                .and_then(|v| v["cmd"].as_str())
                .unwrap_or(body)
                .trim();
            if matches!(
                cmd,
                "SPLIT_X_LEFT" | "SPLIT_X_RIGHT" | "SPLIT_Y_UP" | "SPLIT_Y_DOWN" | "SPLIT_RESET"
            ) {
                let (otx, orx) = oneshot::channel();
                let _ = tx.unbounded_send(ShellMsg::WmCommand {
                    cmd: cmd.to_string(),
                    reply: Some(otx),
                });
                match orx.await {
                    Ok(Ok(plan)) => (
                        "200 OK",
                        "application/json",
                        serde_json::json!({
                            "ok": true,
                            "split_x_pct": plan.split_x_pct,
                            "split_y_pct": plan.split_y_pct,
                        })
                        .to_string(),
                    ),
                    _ => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
                }
            } else {
                ("400 Bad Request", "application/json", r#"{"ok":false,"error":"invalid split cmd"}"#.into())
            }
        }
        ("POST", p) if p.starts_with("/_hirsel/units/") && p.ends_with("/compile") => {
            let name = p
                .trim_start_matches("/_hirsel/units/")
                .trim_end_matches("/compile")
                .to_string();
            let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
            let source = parsed
                .as_ref()
                .and_then(|v| v["source"].as_str())
                .unwrap_or(body)
                .to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::UnitCompile { name, source, reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("POST", p) if p.starts_with("/_hirsel/units/") && p.ends_with("/run") => {
            let name = p
                .trim_start_matches("/_hirsel/units/")
                .trim_end_matches("/run")
                .to_string();
            let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
            let args: Vec<String> = parsed
                .as_ref()
                .and_then(|v| v["args"].as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::UnitRun { name, args, reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("POST", p) if p.starts_with("/_hirsel/units/") && p.ends_with("/delete") => {
            let name = p
                .trim_start_matches("/_hirsel/units/")
                .trim_end_matches("/delete")
                .to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::UnitDrop { name, reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("GET", "/_hirsel/instances") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::InstancesList { reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"[]"#.into()),
            }
        }
        ("POST", "/_hirsel/instances/spawn") => {
            let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
            let unit = parsed
                .as_ref()
                .and_then(|v| v["unit"].as_str())
                .unwrap_or("")
                .to_string();
            let args = parsed
                .as_ref()
                .and_then(|v| v["args"].as_str())
                .unwrap_or("")
                .to_string();
            let target = parsed
                .as_ref()
                .and_then(|v| v["target"].as_str())
                .unwrap_or("flatland")
                .to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::InstanceSpawn { unit, args, target, reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("POST", p) if p.starts_with("/_hirsel/instances/") && p.ends_with("/event") => {
            let id = p
                .trim_start_matches("/_hirsel/instances/")
                .trim_end_matches("/event")
                .replace("%23", "#")
                .replace("%20", " ");
            let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
            let event = parsed
                .as_ref()
                .and_then(|v| v["event"].as_str())
                .unwrap_or("")
                .to_string();
            let field = parsed
                .as_ref()
                .and_then(|v| v["field"].as_str())
                .unwrap_or("")
                .to_string();
            let value = parsed
                .as_ref()
                .and_then(|v| v["value"].as_str())
                .unwrap_or("")
                .to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::InstanceEvent { id, event, field, value, reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("POST", p) if p.starts_with("/_hirsel/instances/") && p.ends_with("/move") => {
            let id = p
                .trim_start_matches("/_hirsel/instances/")
                .trim_end_matches("/move")
                .replace("%23", "#")
                .replace("%20", " ");
            let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
            let target = parsed
                .as_ref()
                .and_then(|v| v["target"].as_str())
                .unwrap_or("flatland")
                .to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::InstanceMove { id, target, reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("POST", p) if p.starts_with("/_hirsel/instances/") && p.ends_with("/close") => {
            let id = p
                .trim_start_matches("/_hirsel/instances/")
                .trim_end_matches("/close")
                .replace("%23", "#")
                .replace("%20", " ");
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::InstanceClose { id, reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("GET", p) if p.starts_with("/_hirsel/which/") => {
            let name = p
                .trim_start_matches("/_hirsel/which/")
                .split('?')
                .next()
                .unwrap_or("")
                .to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::Which { name, reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("GET", p) if p == "/_hirsel/devices" || p.starts_with("/_hirsel/devices?") => {
            let mode = p
                .split("mode=")
                .nth(1)
                .map(|s| s.split('&').next().unwrap_or("raw"))
                .unwrap_or("raw")
                .to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::GetDevices { mode, reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("GET", "/_hirsel/tree") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::GetOsTree { reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"tree"}"#.into()),
            }
        }
        ("GET", "/_hirsel/activity") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::GetActivity { reply: otx });
            match orx.await {
                Ok(snap) => ("200 OK", "application/json", serde_json::to_string(&snap)?),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"activity"}"#.into()),
            }
        }
        ("POST", "/_hirsel/activity/restart") => {
            let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
            let name = parsed
                .as_ref()
                .and_then(|v| v["name"].as_str())
                .unwrap_or(body)
                .trim()
                .to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::ActivityRestart { name, reply: Some(otx) });
            match orx.await {
                Ok(Ok(v)) => ("200 OK", "application/json", v.to_string()),
                Ok(Err(e)) => ("400 Bad Request", "application/json", serde_json::json!({"ok": false, "error": format!("{e:#}")}).to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("GET", "/_hirsel/shell") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::ShellGet { reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"shell"}"#.into()),
            }
        }
        ("POST", "/_hirsel/shell") => {
            let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
            let cmd = parsed
                .as_ref()
                .and_then(|v| v["cmd"].as_str())
                .unwrap_or(body)
                .to_string();
            let cols = parsed
                .as_ref()
                .and_then(|v| v["cols"].as_u64())
                .map(|c| c as usize);
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::ShellExec { cmd, cols, reply: Some(otx) });
            match orx.await {
                Ok(res) => ("200 OK", "application/json", serde_json::to_string(&res)?),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("POST", "/_hirsel/hirsel") => {
            let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
            let source = parsed
                .as_ref()
                .and_then(|v| v["source"].as_str())
                .unwrap_or(body)
                .to_string();
            let check_only = parsed
                .as_ref()
                .and_then(|v| v["op"].as_str())
                .map(|o| o == "check")
                .unwrap_or(false);
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::HirselEval { source, check_only, reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("GET", "/_hirsel/apps") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::AppsList { reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"apps":[]}"#.into()),
            }
        }
        ("GET", p) if p.starts_with("/_hirsel/apps/") => {
            let name = p.trim_start_matches("/_hirsel/apps/").trim_end_matches('/').to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::AppGet { name, reply: otx });
            match orx.await {
                Ok(Some(v)) => ("200 OK", "application/json", v.to_string()),
                Ok(None) => ("404 Not Found", "application/json", r#"{"error":"app_not_found"}"#.into()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"apps"}"#.into()),
            }
        }
        ("POST", p) if p.starts_with("/_hirsel/apps/") && p.ends_with("/source") => {
            let name = p
                .trim_start_matches("/_hirsel/apps/")
                .trim_end_matches("/source")
                .to_string();
            let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
            let source = parsed
                .as_ref()
                .and_then(|v| v["source"].as_str())
                .unwrap_or(body)
                .to_string();
            let note = parsed
                .as_ref()
                .and_then(|v| v["note"].as_str())
                .unwrap_or("live update")
                .to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::AppUpdate { name, source, note, reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("POST", p) if p.starts_with("/_hirsel/apps/") && p.ends_with("/rollback") => {
            let name = p
                .trim_start_matches("/_hirsel/apps/")
                .trim_end_matches("/rollback")
                .to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::AppRollback { name, reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("POST", p) if p.starts_with("/_hirsel/apps/") && p.ends_with("/run") => {
            let name = p
                .trim_start_matches("/_hirsel/apps/")
                .trim_end_matches("/run")
                .to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::AppRun { name, reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("POST", "/_hirsel/ui-tree") => {
            let tree = serde_json::from_str::<serde_json::Value>(body).unwrap_or_default();
            let _ = tx.unbounded_send(ShellMsg::SetFigmentsUiTree { tree });
            ("200 OK", "application/json", r#"{"ok":true}"#.to_string())
        }
        ("GET", "/_hirsel/settings") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::GetSettings { reply: otx });
            match orx.await {
                Ok(st) => (
                    "200 OK",
                    "application/json",
                    serde_json::json!({
                        "wifi_enabled": st.wifi_enabled,
                        "wifi_ssid": st.wifi_ssid,
                        "wifi_security": st.wifi_security,
                        "wifi_saved": st.wifi_saved,
                        "wifi_passphrase_len": st.wifi_passphrase_len,
                        "net_mode": st.net_mode,
                        "dns_primary": st.dns_primary,
                        "dns_secondary": st.dns_secondary,
                        "ui_scale_pct": st.ui_scale_pct,
                        "phys_w": st.phys_w,
                        "phys_h": st.phys_h,
                        "settings_open_seq": st.settings_open_seq,
                    })
                    .to_string(),
                ),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"settings"}"#.into()),
            }
        }
        ("POST", "/_hirsel/settings") => {
            let parsed = serde_json::from_str::<serde_json::Value>(body).unwrap_or_default();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::UpdateSettings { payload: parsed, reply: otx });
            match orx.await {
                Ok(st) => (
                    "200 OK",
                    "application/json",
                    serde_json::json!({
                        "ok": true,
                        "wifi_enabled": st.wifi_enabled,
                        "wifi_ssid": st.wifi_ssid,
                        "wifi_security": st.wifi_security,
                        "wifi_saved": st.wifi_saved,
                        "wifi_passphrase_len": st.wifi_passphrase_len,
                        "net_mode": st.net_mode,
                        "dns_primary": st.dns_primary,
                        "dns_secondary": st.dns_secondary,
                        "ui_scale_pct": st.ui_scale_pct,
                        "phys_w": st.phys_w,
                        "phys_h": st.phys_h,
                    })
                    .to_string(),
                ),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"settings"}"#.into()),
            }
        }
        ("GET", "/_hirsel/network") => {
            let eg = egress_health(&egress).await.ok();
            let tls_roots = eg.as_ref().and_then(|v| v["tls_roots"].as_u64()).unwrap_or(99);
            let wlan_present = std::path::Path::new("/svc/fuchsia.wlan.policy.ClientProvider").exists();
            (
                "200 OK",
                "application/json",
                serde_json::json!({
                    "ethernet": "virtio-net · up",
                    "vm_subnet": "10.0.3.2/24 -> FIDL",
                    "tls_roots": tls_roots,
                    "wlan_hardware": wlan_present,
                    "wlan_note": if wlan_present {
                        "WLAN hardware detected · ready to connect."
                    } else {
                        "QEMU virtio-net active · Wi-Fi config persisted on Fxfs for bare-metal WLAN."
                    }
                })
                .to_string(),
            )
        }
        ("GET", "/_hirsel/theme") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::GetTheme { reply: otx });
            match orx.await {
                Ok(theme) => ("200 OK", "application/json", serde_json::json!({ "theme": theme }).to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"theme":"darkroom"}"#.into()),
            }
        }
        ("POST", "/_hirsel/theme") => {
            let parsed = serde_json::from_str::<serde_json::Value>(body).unwrap_or_default();
            let theme = parsed["theme"].as_str().unwrap_or("darkroom").to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::SetTheme { theme, reply: otx });
            match orx.await {
                Ok(t) => ("200 OK", "application/json", serde_json::json!({ "theme": t }).to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"theme"}"#.into()),
            }
        }
        ("GET", "/_hirsel/diag") => {
            let log_lines = diag.lock().map(|g| g.clone()).unwrap_or_default();
            ("200 OK", "application/json", serde_json::json!({ "diag": log_lines }).to_string())
        }
        ("GET", "/") | ("GET", "/index.html") => (
            "200 OK",
            "text/html; charset=utf-8",
            web_content::FIGMENTS_INDEX_HTML.replace("__HIRSEL_TOKEN__", session_token),
        ),
        ("GET", p) if p.starts_with("/app-ui/") => {
            let id = p
                .trim_start_matches("/app-ui/")
                .split('?')
                .next()
                .unwrap_or("")
                .replace("%23", "#")
                .replace("%20", " ");
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::GetTheme { reply: otx });
            let theme = orx.await.unwrap_or_else(|_| "darkroom".to_string());
            (
                "200 OK",
                "text/html; charset=utf-8",
                web_content::render_standalone_instance_html(&id, &theme),
            )
        }
        ("GET", "/_hirsel/ink") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::GetInk { reply: otx });
            match orx.await {
                Ok(strokes) => ("200 OK", "application/json", serde_json::json!({"strokes": strokes}).to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"strokes":[]}"#.into()),
            }
        }
        ("POST", "/_hirsel/ink") => {
            let stroke = serde_json::from_str::<serde_json::Value>(body).unwrap_or_default();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::AddInk { stroke, reply: otx });
            match orx.await {
                Ok(strokes) => ("200 OK", "application/json", serde_json::json!({"strokes": strokes}).to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"ink"}"#.into()),
            }
        }
        ("GET", "/_hirsel/vms") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::ListVms { reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"vms":[]}"#.into()),
            }
        }
        ("POST", "/_hirsel/vms") => {
            let parsed = serde_json::from_str::<serde_json::Value>(body).unwrap_or_default();
            let op = parsed["op"].as_str().unwrap_or("spawn");
            let name = parsed["name"].as_str().unwrap_or("vm-test").to_string();
            if op == "exec" {
                let cmd = parsed["cmd"].as_str().unwrap_or("hostname && uname -r").to_string();
                let (otx, orx) = oneshot::channel();
                let _ = tx.unbounded_send(ShellMsg::ExecNamedVm { name, cmd, reply: otx });
                match orx.await {
                    Ok(Ok(r)) => ("200 OK", "application/json", serde_json::json!({"ok": r.exit_code == 0, "exit_code": r.exit_code, "stdout": r.stdout}).to_string()),
                    Ok(Err(e)) => ("503 Service Unavailable", "application/json", serde_json::json!({"ok": false, "error": format!("{e:#}")}).to_string()),
                    Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
                }
            } else {
                let (otx, orx) = oneshot::channel();
                let _ = tx.unbounded_send(ShellMsg::SpawnNamedVm { name, reply: otx });
                match orx.await {
                    Ok(Ok(v)) => ("200 OK", "application/json", v.to_string()),
                    Ok(Err(e)) => ("500 Internal Server Error", "application/json", serde_json::json!({"ok": false, "error": format!("{e:#}")}).to_string()),
                    Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
                }
            }
        }
        ("GET", "/untrusted") => {
            ("200 OK", "text/html; charset=utf-8", web_content::UNTRUSTED_WEB_HTML.to_string())
        }
        ("GET", "/_hirsel/echo-target") | ("POST", "/_hirsel/echo-target") => {
            // Verifies host-side egress-gw injected the sealed secret header!
            let injected_key = header_block
                .lines()
                .find_map(|l| l.strip_prefix("X-Hirsel-Egress-Key:").or_else(|| l.strip_prefix("x-hirsel-egress-key:")))
                .map(|v| v.trim().to_string())
                .unwrap_or_default();
            (
                "200 OK",
                "application/json",
                serde_json::json!({
                    "echo": "hirsel-egress-target-ok",
                    "method": method,
                    "secret_present": !injected_key.is_empty(),
                    "secret_len": injected_key.len(),
                })
                .to_string(),
            )
        }
        ("GET", "/_hirsel/state") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::GetState { reply: otx });
            match orx.await {
                Ok(st) => ("200 OK", "application/json", serde_json::to_string(&st)?),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"wm"}"#.into()),
            }
        }
        ("GET", "/_hirsel/audit") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::GetAudit { reply: otx });
            match orx.await {
                Ok(log) => ("200 OK", "application/json", serde_json::json!({"audit": log}).to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"audit"}"#.into()),
            }
        }
        ("GET", "/_hirsel/board") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::GetBoard { reply: otx });
            match orx.await {
                Ok(snap) => ("200 OK", "application/json", serde_json::to_string(&snap)?),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"board"}"#.into()),
            }
        }
        ("POST", "/_hirsel/board") => {
            let parsed = serde_json::from_str::<serde_json::Value>(body).unwrap_or_default();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::BoardOp { payload: parsed, reply: otx });
            match orx.await {
                Ok(Ok(snap)) => ("200 OK", "application/json", serde_json::to_string(&snap)?),
                Ok(Err(e)) => ("500 Internal Server Error", "application/json", serde_json::json!({"error": format!("{e:#}")}).to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"board"}"#.into()),
            }
        }
        ("POST", "/_hirsel/agent-run") => {
            let goal = if body.is_empty() { "Audit workstation and publish verified report".to_string() } else { body.to_string() };
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::AgentRun { goal, reply: otx });
            match orx.await {
                Ok(Ok(val)) => ("200 OK", "application/json", val.to_string()),
                Ok(Err(e)) => ("500 Internal Server Error", "application/json", serde_json::json!({"ok": false, "error": format!("{e:#}")}).to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("POST", "/_hirsel/web-navigate") => {
            let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
            let url = parsed
                .as_ref()
                .and_then(|v| v["url"].as_str())
                .unwrap_or(if body.is_empty() { "http://127.0.0.1:7711/untrusted" } else { body })
                .to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::WebNavigate { url, reply: otx });
            match orx.await {
                Ok(Ok(val)) => ("200 OK", "application/json", val.to_string()),
                Ok(Err(e)) => ("500 Internal Server Error", "application/json", serde_json::json!({"ok": false, "error": format!("{e:#}")}).to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("GET", "/_hirsel/egress-health") => {
            match egress_health(&egress).await {
                Ok(val) => ("200 OK", "application/json", val.to_string()),
                Err(e) => ("503 Service Unavailable", "application/json", serde_json::json!({"ok": false, "error": format!("{e:#}")}).to_string()),
            }
        }
        ("GET", "/_hirsel/system") => {
            let eg = egress_health(&egress).await.ok();
            let vulkan_present = std::path::Path::new("/svc/fuchsia.vulkan.loader.Loader").exists();
            let audio_present = std::path::Path::new("/svc/fuchsia.media.Audio").exists();
            let fxfs_present = std::path::Path::new("/data").exists();
            (
                "200 OK",
                "application/json",
                serde_json::json!({
                    "os": "Hirsel-OS Desktop",
                    "kernel": "Zircon + AMD SVM/NPT",
                    "compositor": "Fuchsia Scenic Flatland + sysmem2",
                    "browser": "Native Chromium 160 (HTML-in-Canvas)",
                    "places": ["hirsel-wm", "hirsel-board", "hirsel-agent", "hirsel-js"],
                    "isolation": {
                        "egress_gw": "private FIDL hirsel.egress.Gateway (zero TCP ports)",
                        "vm_host": "zero /svc pipe relay -> FIDL egress_gw.cm",
                        "figments_api": "per-boot 128-bit X-Hirsel-Token nonce",
                        "untrusted_web": "isolated port :7712 with zero /_hirsel/* routes"
                    },
                    "microvm": { "name": "vm-dev", "guest": "Linux 6.1.102 SMP (2 vCPUs)", "net": "zero-/svc virtio-net -> pipe -> FIDL egress_gw.cm" },
                    "hardware": { "vulkan_loader": vulkan_present, "audio_core": audio_present, "fxfs_data": fxfs_present },
                    "egress_gw": eg
                })
                .to_string(),
            )
        }
        ("GET", "/_hirsel/secrets") => {
            match egress_list_secrets(&egress).await {
                Ok(val) => ("200 OK", "application/json", val.to_string()),
                Err(e) => ("503 Service Unavailable", "application/json", serde_json::json!({"error": format!("{e:#}")}).to_string()),
            }
        }
        ("POST", "/_hirsel/secrets") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::GetState { reply: otx });
            let sas_ok = matches!(orx.await, Ok(st) if st.sas && !st.capture_allowed);
            let parsed = serde_json::from_str::<serde_json::Value>(body).unwrap_or_default();
            let host = parsed["host"].as_str().unwrap_or("");
            let value = parsed["value"].as_str().unwrap_or("");
            match egress_store_secret(&egress, host, value, sas_ok).await {
                Ok((200, val)) => ("200 OK", "application/json", val.to_string()),
                Ok((403, val)) => ("403 Forbidden", "application/json", val.to_string()),
                Ok((_, val)) => ("400 Bad Request", "application/json", val.to_string()),
                Err(e) => ("503 Service Unavailable", "application/json", serde_json::json!({"error": format!("{e:#}")}).to_string()),
            }
        }
        ("POST", "/_hirsel/client-diag") => {
            let info = serde_json::from_str::<serde_json::Value>(body).unwrap_or_else(|_| serde_json::json!({"raw": body}));
            let _ = tx.unbounded_send(ShellMsg::SetClientDiag { info });
            ("200 OK", "application/json", r#"{"ok":true}"#.to_string())
        }
        ("GET", "/_hirsel/client-diag") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::GetClientDiag { reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"client_diag"}"#.into()),
            }
        }
        ("POST", "/_hirsel/click") => {
            let parsed = serde_json::from_str::<serde_json::Value>(body).unwrap_or_default();
            let x = parsed["x"].as_f64().unwrap_or(0.0) as f32;
            let y = parsed["y"].as_f64().unwrap_or(0.0) as f32;
            let _ = tx.unbounded_send(ShellMsg::MouseClick { x, y });
            // Wait briefly for state sync
            fasync::Timer::new(std::time::Duration::from_millis(80)).await;
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::GetState { reply: otx });
            match orx.await {
                Ok(st) => ("200 OK", "application/json", serde_json::to_string(&st)?),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"click"}"#.into()),
            }
        }
        ("POST", "/_hirsel/type") => {
            for ch in raw_body.chars() {
                if ch == '\t' {
                    let _ = tx.unbounded_send(ShellMsg::SasCycleHost);
                } else if ch == '\n' || ch == '\r' {
                    let _ = tx.unbounded_send(ShellMsg::DevKeyEnter);
                } else if !ch.is_control() {
                    let _ = tx.unbounded_send(ShellMsg::DevKeyChar(ch));
                }
            }
            ("200 OK", "application/json", r#"{"ok":true}"#.to_string())
        }
        ("GET", "/_hirsel/vm-status") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::VmStatus { reply: otx });
            match orx.await {
                Ok(ready) => ("200 OK", "application/json", serde_json::json!({"vm_ready": ready}).to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"vm"}"#.into()),
            }
        }
        ("POST", "/_hirsel/codemode") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::JsEval { code: body.to_string(), reply: otx });
            match orx.await {
                Ok(Ok(val)) => ("200 OK", "application/json", val.to_string()),
                Ok(Err(e)) => ("500 Internal Server Error", "application/json", serde_json::json!({"ok": false, "error": format!("{e:#}")}).to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false,"error":"channel"}"#.into()),
            }
        }
        ("POST", "/_hirsel/stage") => {
            let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
            let host = parsed.as_ref().and_then(|v| v["host"].as_str()).unwrap_or("127.0.0.1").to_string();
            let scheme = parsed.as_ref().and_then(|v| v["scheme"].as_str()).unwrap_or("http").to_string();
            let port = parsed.as_ref().and_then(|v| v["port"].as_u64()).unwrap_or(if scheme == "https" { 443 } else { 7780 }) as u16;
            let eff_path = parsed.as_ref().and_then(|v| v["path"].as_str()).unwrap_or("/_hirsel/echo-target").to_string();
            let eff_method = parsed.as_ref().and_then(|v| v["method"].as_str()).unwrap_or("POST").to_string();
            let cost = parsed.as_ref().and_then(|v| v["cost_micros"].as_u64()).unwrap_or(250_000);
            let summary = parsed.as_ref().and_then(|v| v["summary"].as_str()).unwrap_or("POST_/repos/Ascending-AI/figments/pulls").to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::StageEffect {
                effect: StagedHttpEffect { host, port, scheme, path: eff_path, method: eff_method },
                cost_micros: cost,
                summary,
                reply: Some(otx),
            });
            match orx.await {
                Ok(Ok(st)) => ("200 OK", "application/json", serde_json::to_string(&st)?),
                _ => ("500 Internal Server Error", "application/json", r#"{"error":"stage"}"#.into()),
            }
        }
        ("POST", "/_hirsel/approve") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::ApprovePending { reply: Some(otx) });
            match orx.await {
                Ok(Ok(val)) => ("200 OK", "application/json", val.to_string()),
                _ => ("500 Internal Server Error", "application/json", r#"{"error":"approve"}"#.into()),
            }
        }
        ("POST", "/_hirsel/spoof-focus") => {
            let target = if body.is_empty() { "web_untrusted" } else { body };
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::WmCommand {
                cmd: format!("CLIENT_FOCUS {target}"),
                reply: Some(otx),
            });
            match orx.await {
                Ok(Ok(st)) => ("200 OK", "application/json", serde_json::to_string(&st)?),
                _ => ("500 Internal Server Error", "application/json", r#"{"error":"spoof"}"#.into()),
            }
        }
        ("POST", "/_hirsel/cmd") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::WmCommand {
                cmd: body.to_string(),
                reply: Some(otx),
            });
            match orx.await {
                Ok(Ok(st)) => ("200 OK", "application/json", serde_json::to_string(&st)?),
                _ => ("500 Internal Server Error", "application/json", r#"{"error":"cmd"}"#.into()),
            }
        }
        ("POST", "/_hirsel/clipboard") => {
            let parsed = serde_json::from_str::<serde_json::Value>(body).unwrap_or_default();
            let domain = parsed["domain"].as_str().unwrap_or("figments").to_string();
            let text = parsed["text"].as_str().unwrap_or("").to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::ClipSet { domain, text, reply: otx });
            match orx.await {
                Ok(Ok(st)) => ("200 OK", "application/json", serde_json::to_string(&st)?),
                _ => ("500 Internal Server Error", "application/json", r#"{"error":"clip"}"#.into()),
            }
        }
        ("POST", "/_hirsel/powerbox-paste") => {
            let parsed = serde_json::from_str::<serde_json::Value>(body).unwrap_or_default();
            let from = parsed["from"].as_str().unwrap_or("figments").to_string();
            let to = parsed["to"].as_str().unwrap_or("vm_dev").to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::PowerboxPaste { from, to, reply: otx });
            match orx.await {
                Ok(Ok(val)) => ("200 OK", "application/json", val.to_string()),
                _ => ("500 Internal Server Error", "application/json", r#"{"error":"powerbox"}"#.into()),
            }
        }
        ("POST", "/_hirsel/dev-exec") => {
            let cmd = if body.is_empty() { "uname -a".to_string() } else { body.to_string() };
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::DevExec { cmd, reply: Some(otx) });
            match orx.await {
                Ok(Ok(res)) => (
                    "200 OK",
                    "application/json",
                    serde_json::json!({
                        "ok": res.exit_code == 0,
                        "exit_code": res.exit_code,
                        "stdout": res.stdout,
                        "vm": "linux-6.1.102-amd-svm"
                    })
                    .to_string(),
                ),
                Ok(Err(e)) => (
                    "503 Service Unavailable",
                    "application/json",
                    serde_json::json!({"ok": false, "error": format!("{e:#}")}).to_string(),
                ),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("POST", "/_hirsel/proxy") => {
            // Enforces Caretaker revocation via hirsel-wm, then forwards to isolated egress_gw.cm (TLS 1.3 + sealed vault!)
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::GetState { reply: otx });
            match orx.await {
                Ok(st) if !st.agent_conn => (
                    "403 Forbidden",
                    "application/json",
                    serde_json::json!({
                        "allowed": false,
                        "reason": "caretaker_connection_revoked"
                    })
                    .to_string(),
                ),
                Ok(_) => match egress_proxy(&egress, body).await {
                    Ok((200, val)) => ("200 OK", "application/json", val.to_string()),
                    Ok((403, val)) => ("403 Forbidden", "application/json", val.to_string()),
                    Ok((_, val)) => ("502 Bad Gateway", "application/json", val.to_string()),
                    Err(e) => (
                        "503 Service Unavailable",
                        "application/json",
                        serde_json::json!({"allowed": false, "error": format!("{e:#}")}).to_string(),
                    ),
                },
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"wm"}"#.into()),
            }
        }
        _ => ("404 Not Found", "text/plain", "Not Found".to_string()),
    };

    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    stream.write_all(resp.as_bytes()).await?;
    stream.flush().await?;
    Ok(())
}

#[fuchsia::main(logging = true)]
async fn main() -> Result<()> {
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

    spawn_http_server(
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
    spawn_http_server(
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
    spawn_http_server(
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
