use super::*;
use crate::eval_client::EvalClient;
use crate::instances;
use crate::places_client::ScenePlan;
use anyhow::{Context, Result};
use fidl::endpoints::create_proxy;
use fidl_fuchsia_math as fmath;
use fidl_fuchsia_ui_composition as fland;
use fidl_fuchsia_web as fweb;
use fuchsia_async as fasync;
use log::{info, warn};

impl HirselShell {
    pub(super) async fn launch_web_context(&mut self, domain: &'static str, url: &str) -> Result<()> {
        let provider = match &self.web_provider {
            Some(p) => p.clone(),
            None => return Ok(()),
        };

        let svc_client = self
            .build_web_svc_dir()
            .context("build allowlisted /svc with Keyboard proxy for WebEngine Context")?;

        let (context, context_server) = create_proxy::<fweb::ContextMarker>();
        provider.create(
            fweb::CreateContextParams {
                service_directory: Some(svc_client),
                features: Some(
                    fweb::ContextFeatureFlags::NETWORK | fweb::ContextFeatureFlags::KEYBOARD,
                ),
                user_agent_product: Some(format!("HirselOS-{domain}")),
                user_agent_version: Some("0.1".to_string()),
                ..Default::default()
            },
            context_server,
        )?;

        let (frame, frame_server) = create_proxy::<fweb::FrameMarker>();
        context.create_frame_with_params(
            fweb::CreateFrameParams {
                debug_name: Some(format!("hirsel-{domain}")),
                ..Default::default()
            },
            frame_server,
        )?;

        let (view_creation_token, viewport_creation_token) = new_view_creation_token_pair();
        frame.create_view2(fweb::CreateView2Args {
            view_creation_token: Some(view_creation_token),
            ..Default::default()
        })?;

        let (nav, nav_server) = create_proxy::<fweb::NavigationControllerMarker>();
        frame.get_navigation_controller(nav_server)?;
        let nav_clone = nav.clone();
        let target_url = url.to_string();
        fasync::Task::local(async move {
            match nav_clone.load_url(&target_url, fweb::LoadUrlParams::default()).await {
                Ok(Ok(())) => info!("Chromium ({domain}) loaded {target_url}"),
                Ok(Err(e)) => warn!("Chromium ({domain}) load_url err: {e:?}"),
                Err(e) => warn!("Chromium ({domain}) load_url fidl err: {e:?}"),
            }
        })
        .detach();

        let (child_watcher, child_watcher_req) = create_proxy::<fland::ChildViewWatcherMarker>();
        let viewport_content = self.id_gen.next_content_id();
        let viewport_transform = self.id_gen.next_transform_id();
        let border_content = self.id_gen.next_content_id();
        let border_transform = self.id_gen.next_transform_id();

        let init_rect = &self.places.wm_latest.layout.figments;
        self.flatland.create_viewport(
            &viewport_content,
            viewport_creation_token,
            &fland::ViewportProperties {
                logical_size: Some(fmath::SizeU {
                    width: init_rect.w.max(64) as u32,
                    height: init_rect.h.max(64) as u32,
                }),
                ..Default::default()
            },
            child_watcher_req,
        )?;
        self.flatland.create_transform(&viewport_transform)?;
        self.flatland.set_content(&viewport_transform, &viewport_content)?;

        self.flatland.create_transform(&border_transform)?;
        self.flatland.create_filled_rect(&border_content)?;
        self.flatland.set_content(&border_transform, &border_content)?;

        let tx_ref = self.tx.clone();
        fasync::Task::local(async move {
            if let Ok(view_ref) = child_watcher.get_view_ref().await {
                let _ = tx_ref.unbounded_send(ShellMsg::ChildViewRef { domain, view_ref });
            }
        })
        .detach();

        let vp = WebViewport {
            _context: context,
            _frame: frame,
            _nav: nav,
            viewport_transform,
            viewport_content,
            border_transform,
            border_content,
            view_ref: None,
            attached: false,
        };
        if domain == "figments" {
            self.figments_web = Some(vp);
        } else {
            self.untrusted_web = Some(vp);
        }
        info!("Launched Native Chromium 160 context `{domain}` -> {url}");
        Ok(())
    }

    pub(super) async fn ensure_shared_browser_ctx(&mut self) -> Result<Option<fweb::ContextProxy>> {
        if let Some(ref ctx) = self.shared_browser_ctx {
            return Ok(Some(ctx.clone()));
        }
        let Some(provider) = self.web_provider.clone() else {
            return Ok(None);
        };
        let svc_client = self
            .build_web_svc_dir()
            .context("build allowlisted /svc with Keyboard proxy for shared browser Context")?;
        let (context, context_server) = create_proxy::<fweb::ContextMarker>();
        provider.create(
            fweb::CreateContextParams {
                service_directory: Some(svc_client),
                features: Some(
                    fweb::ContextFeatureFlags::NETWORK | fweb::ContextFeatureFlags::KEYBOARD,
                ),
                user_agent_product: Some("HirselOS-BrowserPane".to_string()),
                user_agent_version: Some("0.1".to_string()),
                ..Default::default()
            },
            context_server,
        )?;
        self.shared_browser_ctx = Some(context.clone());
        Ok(Some(context))
    }

    pub(super) async fn ensure_browser_surface(
        &mut self,
        surface_id: &str,
        url: &str,
        w: u32,
        h: u32,
    ) -> Result<bool> {
        if let Some(existing) = self.browser_surfaces.get_mut(surface_id) {
            if !url.is_empty() && existing.current_url != url {
                existing.current_url = url.to_string();
                let nav = existing.nav.clone();
                let u = url.to_string();
                fasync::Task::local(async move {
                    let _ = nav.load_url(&u, fweb::LoadUrlParams::default()).await;
                })
                .detach();
            }
            return Ok(true);
        }
        let Some(ctx) = self.ensure_shared_browser_ctx().await? else {
            return Ok(false);
        };
        let (frame, frame_server) = create_proxy::<fweb::FrameMarker>();
        ctx.create_frame_with_params(
            fweb::CreateFrameParams {
                debug_name: Some(format!("hirsel-ui-{surface_id}")),
                ..Default::default()
            },
            frame_server,
        )?;
        let (view_creation_token, viewport_creation_token) = new_view_creation_token_pair();
        frame.create_view2(fweb::CreateView2Args {
            view_creation_token: Some(view_creation_token),
            ..Default::default()
        })?;
        let (nav, nav_server) = create_proxy::<fweb::NavigationControllerMarker>();
        frame.get_navigation_controller(nav_server)?;
        if !url.is_empty() {
            let nav_clone = nav.clone();
            let u = url.to_string();
            fasync::Task::local(async move {
                let _ = nav_clone.load_url(&u, fweb::LoadUrlParams::default()).await;
            })
            .detach();
        }
        let (child_watcher, child_watcher_req) = create_proxy::<fland::ChildViewWatcherMarker>();
        let viewport_content = self.id_gen.next_content_id();
        let viewport_transform = self.id_gen.next_transform_id();
        self.flatland.create_viewport(
            &viewport_content,
            viewport_creation_token,
            &fland::ViewportProperties {
                logical_size: Some(fmath::SizeU { width: w.max(64), height: h.max(64) }),
                ..Default::default()
            },
            child_watcher_req,
        )?;
        self.flatland.create_transform(&viewport_transform)?;
        self.flatland.set_content(&viewport_transform, &viewport_content)?;
        let tx_ref = self.tx.clone();
        let sid_ref = surface_id.to_string();
        fasync::Task::local(async move {
            if let Ok(view_ref) = child_watcher.get_view_ref().await {
                let _ = tx_ref.unbounded_send(ShellMsg::BrowserViewRef {
                    surface_id: sid_ref,
                    view_ref,
                });
            }
        })
        .detach();
        self.browser_surfaces.insert(
            surface_id.to_string(),
            BrowserSurfaceFrame {
                _frame: frame,
                nav,
                viewport_transform,
                viewport_content,
                view_ref: None,
                current_url: url.to_string(),
                attached: false,
            },
        );
        Ok(true)
    }

    pub(super) async fn respawn_eval_client(&mut self) {
        if let Some(old) = self.eval_client.take() {
            old.kill();
        }
        match EvalClient::spawn().await {
            Ok(mut fresh) => {
                for (uname, urec) in &self.repl.units {
                    let _ = fresh.compile_unit(uname, &urec.source).await;
                }
                self.eval_client = Some(fresh);
            }
            Err(e) => warn!("Failed to respawn hirsel-eval after timeout: {e:#}"),
        }
    }

    pub(super) async fn evaluate_wm_layout(&mut self, plan: &ScenePlan) -> Option<instances::WmLayoutPlan> {
        // Never run user-editable `wm` code while SAS or Approval Ceremony is locked!
        if !self.wm_custom_active || plan.sas || plan.outbox.status == "staged" {
            return None;
        }
        let flatland_ids = self.instances.flatland_ids();
        let stdin = instances::build_wm_stdin(
            plan.w as u32,
            plan.h as u32,
            TOP_BAR_H,
            plan.split_x_pct as u32,
            plan.split_y_pct as u32,
            &plan.focused,
            plan.sas,
            &plan.room,
            plan.layout.vm_dev.is_some(),
            plan.layout.activity.is_some(),
            plan.layout.web.is_some(),
            &flatland_ids,
        );
        let run_res = match self.eval_client.as_mut() {
            Some(ev) => ev.run_unit_bounded("wm", &stdin, 8 * 1024 * 1024, 500).await,
            None => return None,
        };
        let res = match run_res {
            Ok(r) => r,
            Err(e) => {
                warn!("Custom `wm` unit failed/timed out ({e:#}); respawning hirsel-eval and falling back to hirsel-wm");
                self.respawn_eval_client().await;
                return None;
            }
        };
        if !res.ok {
            return None;
        }
        let json_out = res.json_out?;
        let wm_plan = instances::WmLayoutPlan::from_json(&json_out).ok()?;
        let pane_refs: Vec<&str> = flatland_ids.iter().map(|s| s.as_str()).collect();
        if wm_plan
            .validate_normal(plan.w as i32, plan.h as i32, TOP_BAR_H as i32, &pane_refs)
            .is_err()
        {
            return None;
        }
        if plan.sas && wm_plan.validate_sas_locked().is_err() {
            return None;
        }
        Some(wm_plan)
    }

    pub(super) fn release_web_viewport(&self, vp: WebViewport) {
        let zero = fland::ContentId { value: 0 };
        let _ = self.flatland.set_hit_regions(&vp.border_transform, &[]);
        let _ = self.flatland.set_content(&vp.border_transform, &zero);
        let _ = self.flatland.release_filled_rect(&vp.border_content);
        let _ = self.flatland.release_transform(&vp.border_transform);
        let _ = self.flatland.set_content(&vp.viewport_transform, &zero);
        let fut = self.flatland.release_viewport(&vp.viewport_content);
        fasync::Task::local(async move {
            let _ = fut.await;
        })
        .detach();
        let _ = self.flatland.release_transform(&vp.viewport_transform);
    }

    /// Explicitly release Flatland images, transforms, and embedded browser viewports
    /// ONLY when an instance is truly closed or moved out of Flatland (never on hide/tab/ws switch!).
    pub(super) fn destroy_instance_resources(&mut self, id: &str) {
        let zero = fland::ContentId { value: 0 };
        if let Some(p) = self.instance_panes.remove(id) {
            if let Some(surf) = p.surface {
                surf.release(&self.flatland);
            }
            let _ = self.flatland.set_hit_regions(&p.border_transform, &[]);
            let _ = self.flatland.set_content(&p.transform, &zero);
            let _ = self.flatland.release_transform(&p.transform);
            let _ = self.flatland.set_content(&p.border_transform, &zero);
            let _ = self.flatland.release_filled_rect(&p.border_content);
            let _ = self.flatland.release_transform(&p.border_transform);
        }
        let prefix = format!("{id}::");
        let doomed_keys: Vec<String> = self
            .browser_surfaces
            .keys()
            .filter(|k| k.as_str() == id || k.starts_with(&prefix))
            .cloned()
            .collect();
        for k in doomed_keys {
            if let Some(bs) = self.browser_surfaces.remove(&k) {
                let _ = self.flatland.set_content(&bs.viewport_transform, &zero);
                let fut = self.flatland.release_viewport(&bs.viewport_content);
                fasync::Task::local(async move {
                    let _ = fut.await;
                })
                .detach();
                let _ = self.flatland.release_transform(&bs.viewport_transform);
            }
        }
    }


}
