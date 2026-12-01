use super::*;
use crate::activity::{ActivitySnapshot, ProcessHandleRef};
use crate::apps::ActivityAlert;
use crate::assets_client::AssetsClient;
use crate::eval_client::EvalClient;
use crate::instances;
use crate::js_client::JsSandboxClient;
use crate::script;
use crate::vm_client::VmExecResult;
use anyhow::Result;
use fidl_fuchsia_math as fmath;
use fidl_fuchsia_web as fweb;

impl HirselShell {
    pub(super) async fn run_dev_exec(&mut self, cmd: String) -> Result<VmExecResult> {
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

    pub(super) async fn collect_activity(&mut self) -> ActivitySnapshot {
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

    pub(super) async fn restart_place(&mut self, name: &str) -> Result<serde_json::Value> {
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

    pub(super) fn settings_public_json(&self) -> serde_json::Value {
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

    pub(super) fn build_tree_and_stdin(&self) -> (serde_json::Value, String) {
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

    pub(super) async fn apply_ui_scale(&mut self, pct: u32) {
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

    pub(super) async fn apply_theme_room(&mut self, theme: &str) -> bool {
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

    pub(super) async fn apply_wm_open_close(&mut self, app: &str, mode: &str) -> serde_json::Value {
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

    pub(super) fn find_free_card_slot(&self, w: u64, h: u64) -> (u64, u64) {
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

    pub(super) async fn apply_hirsel_ops(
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

    pub(super) async fn run_hirsel(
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

    pub(super) async fn run_live_app(&mut self, name: &str) -> serde_json::Value {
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

    pub(super) async fn update_live_app(&mut self, name: &str, new_source: String, note: &str) -> serde_json::Value {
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

    pub(super) async fn rollback_live_app(&mut self, name: &str) -> serde_json::Value {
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


}
