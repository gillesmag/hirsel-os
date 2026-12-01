use super::*;
use crate::acp_bridge;
use crate::instances;

impl HirselShell {
    pub(super) async fn handle_mcp_rpc(&mut self, request_json: &str) -> serde_json::Value {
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


}
