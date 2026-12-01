use super::state::{
    AcpState, RunningProviderVm, canonical_provider_id, estimate_cost_micros, estimate_tokens,
    refresh_sealed_keys,
};
use super::vm_runner::{vm_acp_call, write_all_zx};
use anyhow::{Context, Result, anyhow};
use fidl_fuchsia_hirsel_egress as fegress;
use fuchsia_async as fasync;
use futures::AsyncReadExt;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub async fn direct_egress_complete(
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

pub async fn run_tiered_completion(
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

pub fn record_usage(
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

