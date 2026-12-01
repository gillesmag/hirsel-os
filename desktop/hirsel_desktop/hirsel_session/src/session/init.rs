use super::*;
use crate::activity::ActivityMonitor;
use crate::apps::AppRegistry;
use crate::assets_client::AssetsClient;
use crate::eval_client::EvalClient;
use crate::instances;
use crate::js_client::JsSandboxClient;
use crate::painter;
use crate::places_client::PlacesClient;
use crate::repl::HirselReplState;
use crate::shell::ShellState;
use crate::vm_client::{VmClient, VmEvent};
use crate::vt100;
use crate::wm_input;
use anyhow::{Context, Result};
use fidl::endpoints::create_proxy;
use fidl_fuchsia_io as fio;
use fidl_fuchsia_math as fmath;
use fidl_fuchsia_session_scene as scene;
use fidl_fuchsia_ui_composition as fland;
use fidl_fuchsia_ui_pointer as fptr;
use fidl_fuchsia_ui_views as fviews;
use fidl_fuchsia_web as fweb;
use fuchsia_async as fasync;
use fuchsia_component::client::connect_to_protocol;
use futures::StreamExt;
use futures::channel::mpsc::{UnboundedSender, unbounded};
use log::{error, info, warn};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

impl HirselShell {
    pub(super) async fn new(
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
        super::input::spawn_keyboard_listener(
            root_view_ref_for_kb,
            tx.clone(),
            Arc::clone(&input_locked_flag),
        );
        super::input::spawn_mouse_listener(mouse_source, tx.clone());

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

    pub(super) fn persist_state(&self) {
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

    pub(super) fn push_dev_log(&mut self, line: String) {
        for part in line.lines() {
            let trimmed = part.trim_end();
            if trimmed.is_empty() {
                continue;
            }
            self.dev_vt.push_line(trimmed);
            self.shell_state.push_output(trimmed);
        }
    }

    pub(super) fn persist_ink(&self) {
        use std::io::Write as _;
        if let Ok(json) = serde_json::to_string(&self.ink_strokes) {
            if let Ok(mut f) = std::fs::File::create(INK_PATH) {
                let _ = f.write_all(json.as_bytes()).and_then(|_| f.sync_all());
            }
        }
    }

    pub(super) fn persist_settings(&self) {
        use std::io::Write as _;
        if let Ok(json) = serde_json::to_string_pretty(&self.settings) {
            if let Ok(mut f) = std::fs::File::create(SETTINGS_PATH) {
                let _ = f.write_all(json.as_bytes()).and_then(|_| f.sync_all());
            }
        }
    }

    pub(super) fn build_web_svc_dir(&self) -> Result<fidl::endpoints::ClientEnd<fio::DirectoryMarker>> {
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


}
