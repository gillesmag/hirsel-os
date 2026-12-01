use super::*;
use crate::hw;
use crate::instances;
use crate::painter;
use crate::shell::{self, ShellBuiltin, ShellExecResponse};

impl HirselShell {
    pub(super) async fn exec_shell_cmd(&mut self, raw: &str) -> ShellExecResponse {
        self.exec_shell_cmd_with_cols(raw, None).await
    }

    pub(super) async fn exec_shell_cmd_with_cols(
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


}
