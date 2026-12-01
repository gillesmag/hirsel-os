// hirsel_acp.cm: Native Hirsel-OS Agent Client Protocol (ACP) Bus & Token Broker Daemon.

mod acp;

use acp::completion::run_tiered_completion;
use acp::rpc::{handle_acp_rpc, handle_control};
use acp::state::{
    AcpState, ProviderInfo, ProviderUsage, StreamSub, default_providers, load_config,
    load_sessions, refresh_sealed_keys,
};
use anyhow::{Context, Result};
use fidl_fuchsia_hirsel_acp::{
    BusRequest, BusRequestStream, TokenBrokerRequest, TokenBrokerRequestStream,
};
use fidl_fuchsia_hirsel_egress as fegress;
use fidl_fuchsia_kernel as fkernel;
use fuchsia_component::client::connect_to_protocol;
use fuchsia_component::server::ServiceFs;
use futures::{StreamExt, TryStreamExt};
use log::info;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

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
