use super::completion::run_tiered_completion;
use super::state::{
    AcpMessage, AcpSession, AcpState, ProviderInfo, RunningProviderVm, TierRoute, b64_encode,
    broadcast_event, canonical_provider_id, refresh_sealed_keys, save_config, save_sessions,
};
use super::vm_runner::{boot_provider_vm, stop_provider_vm};
use futures::AsyncWriteExt;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use zx::Task;

pub async fn handle_acp_rpc(state: &Arc<Mutex<AcpState>>, request_json: &str) -> String {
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

pub async fn handle_control(state: &Arc<Mutex<AcpState>>, op: &str, arg: &str) -> String {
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

