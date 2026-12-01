use super::state::{
    AcpState, RunningProviderVm, b64_decode, b64_encode, broadcast_event, canonical_provider_id,
};
use anyhow::{Context, Result, anyhow};
use fidl::endpoints::Proxy;
use fidl_fuchsia_hirsel_egress as fegress;
use fidl_fuchsia_io as fio;
use fidl_fuchsia_kernel as fkernel;
use fuchsia_async as fasync;
use fuchsia_component::client::connect_to_protocol;
use fuchsia_runtime::{HandleInfo, HandleType, job_default};
use futures::channel::oneshot;
use futures::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, io::BufReader};
use log::{info, warn};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use zx::Task;

pub fn write_all_zx(sock: &zx::Socket, mut data: &[u8]) {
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
pub async fn boot_provider_vm(state: &Arc<Mutex<AcpState>>, provider_id: &str) -> Result<Value> {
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

pub async fn stop_provider_vm(state: &Arc<Mutex<AcpState>>, provider_id: &str) -> Result<Value> {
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

pub async fn relay_vm_http_egress(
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
pub async fn vm_acp_call(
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

