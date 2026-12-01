use super::*;
use crate::hw;
use crate::instances;
use crate::vm_client::{self, VmClient, VmEvent};
use crate::wm_input;
use anyhow::Result;
use fidl_fuchsia_hardware_power_statecontrol as fpower;
use fidl_fuchsia_math as fmath;
use fidl_fuchsia_web as fweb;
use fuchsia_async as fasync;
use fuchsia_component::client::connect_to_protocol;
use futures::StreamExt;
use futures::channel::mpsc::unbounded;
use log::{error, info};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

impl HirselShell {
    pub(super) async fn handle(&mut self, msg: ShellMsg) {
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
            ShellMsg::MouseClick { x, y } => self.handle_mouse_click(x, y).await,
            ShellMsg::MouseMove { x, y } => self.handle_mouse_move(x, y).await,
            ShellMsg::MouseUp { x, y } => self.handle_mouse_up(x, y).await,
            ShellMsg::MouseExit => self.handle_mouse_exit().await,
            ShellMsg::SasCycleHost => self.handle_sas_cycle_host().await,
            ShellMsg::DevKeyChar(ch) => self.handle_dev_key_char(ch).await,
            ShellMsg::DevKeyBackspace => self.handle_dev_key_backspace().await,
            ShellMsg::DevKeyEnter => self.handle_dev_key_enter().await,
            ShellMsg::KeyUp => self.handle_key_up().await,
            ShellMsg::KeyDown => self.handle_key_down().await,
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


}
