use super::*;
use crate::instances;
use crate::places_client::ScenePlan;
use crate::repl::HirselReplState;
use crate::shell;
use crate::wm_input;
use anyhow::Result;

impl HirselShell {
    pub(super) fn build_stdin_with_args(&self, args: &[String]) -> String {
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

    pub(super) async fn verify_wm_unit_invariants(&mut self) -> Result<()> {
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

    pub(super) async fn compile_hirsel_unit(&mut self, name: &str, source: &str) -> serde_json::Value {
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

    pub(super) async fn run_hirsel_unit(&mut self, name: &str, args: &[String]) -> serde_json::Value {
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

    pub(super) async fn drop_hirsel_unit(&mut self, name: &str) -> serde_json::Value {
        let name = name.trim();
        if let Some(ev) = self.eval_client.as_mut() {
            let _ = ev.drop_unit(name).await;
        }
        let removed = self.repl.remove_unit(name);
        self.shell_state.units_count = self.repl.units.len();
        serde_json::json!({ "ok": removed, "dropped": name })
    }

    pub(super) fn which_command(&self, raw_name: &str) -> serde_json::Value {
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

    pub(super) async fn spawn_instance(
        &mut self,
        unit: &str,
        args: &str,
        target: instances::RenderTarget,
    ) -> serde_json::Value {
        self.spawn_instance_with_opts(unit, args, target, false, None).await
    }

    pub(super) async fn spawn_instance_with_opts(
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

    pub(super) async fn dispatch_instance_event(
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

    pub(super) async fn move_instance(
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

    pub(super) async fn close_instance(&mut self, id: &str) -> serde_json::Value {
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

    pub(super) fn wm_status_json(&self) -> serde_json::Value {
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

    pub(super) async fn exec_wm_subcommand(&mut self, args: &[String]) -> (bool, serde_json::Value) {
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

    pub(super) async fn dispatch_wm_shell_cmd(&mut self, cmd: &str) -> (bool, serde_json::Value) {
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

    pub(super) fn sync_focused_instance_from_plan(&mut self, plan: &ScenePlan) {
        if self.instances.get(&plan.focused).is_some() {
            self.focused_instance = Some(plan.focused.clone());
        } else {
            self.focused_instance = None;
        }
    }

    pub(super) async fn eval_repl_line(&mut self, raw_line: &str) -> serde_json::Value {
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


}
