use super::*;
use crate::flatland_ui;
use crate::instances;
use crate::painter;
use crate::places_client::{self, RectJson, ScenePlan};
use crate::wm_input;
use anyhow::Result;
use fidl_fuchsia_math as fmath;
use fidl_fuchsia_ui_composition as fland;
use fidl_fuchsia_ui_views as fviews;
use fuchsia_async as fasync;
use log::error;
use std::sync::atomic::Ordering;

impl HirselShell {
    pub(super) fn place_border_and_inner(
        flatland: &fland::FlatlandProxy,
        border_transform: &fland::TransformId,
        border_content: &fland::ContentId,
        inner_transform: &fland::TransformId,
        rect: &RectJson,
        color: fland::ColorRgba,
        is_floating: bool,
    ) -> Result<()> {
        let bx = (rect.x as i32 - BORDER_PX).max(0);
        let by = (rect.y as i32 - BORDER_PX).max(TOP_BAR_H as i32);
        let bw = rect.w as u32 + (BORDER_PX as u32) * 2;
        let bh = rect.h as u32 + (BORDER_PX as u32) * 2;
        flatland.set_solid_fill(border_content, &color, &fmath::SizeU { width: bw, height: bh })?;
        flatland.set_translation(border_transform, &fmath::Vec_ { x: bx, y: by })?;
        flatland.set_translation(
            inner_transform,
            &fmath::Vec_ { x: rect.x as i32, y: rect.y as i32 },
        )?;
        if is_floating {
            let g = wm_input::RESIZE_STRIP_OUTER_PX;
            flatland.set_hit_regions(
                border_transform,
                &[fland::HitRegion {
                    region: fmath::RectF {
                        x: -g,
                        y: -g,
                        width: (bw as f32) + g * 2.0,
                        height: (bh as f32) + g * 2.0,
                    },
                    hit_test: fland::HitTestInteraction::Default,
                }],
            )?;
        } else {
            flatland.set_hit_regions(border_transform, &[])?;
        }
        Ok(())
    }

    /// Detects a double-click on a window's title bar (within 450ms and 16px).
    /// Callers route the toggle to `hirsel-wm` (`TOGGLE_FULLSCREEN <id>`).
    pub(super) fn check_title_double_click(&mut self, window_id: &str, x: f32, y: f32) -> bool {
        let now = std::time::Instant::now();
        let is_dbl = self
            .last_title_click
            .as_ref()
            .map(|(id, ts, lx, ly)| {
                id == window_id
                    && now.duration_since(*ts) <= std::time::Duration::from_millis(450)
                    && (x - *lx).abs() <= 16.0
                    && (y - *ly).abs() <= 16.0
            })
            .unwrap_or(false);
        if is_dbl {
            self.last_title_click = None;
            true
        } else {
            self.last_title_click = Some((window_id.to_string(), now, x, y));
            false
        }
    }

    pub(super) fn apply_move_preview_offset(&self, win_id: &str, r: &RectJson) -> RectJson {
        if let wm_input::PointerOp::MoveFloating {
            win_id: ref target,
            cur_x,
            cur_y,
            moved: true,
            ..
        } = self.pointer_op
        {
            if target == win_id {
                return RectJson {
                    x: cur_x.max(0) as u64,
                    y: cur_y.max(TOP_BAR_H as i32) as u64,
                    w: r.w,
                    h: r.h,
                };
            }
        }
        r.clone()
    }

    pub(super) fn push_unique_transform(list: &mut Vec<fland::TransformId>, tid: fland::TransformId) {
        if !list.iter().any(|t| t.value == tid.value) && list.len() < 64 {
            list.push(tid);
        }
    }

    pub(super) async fn apply_scene(&mut self) -> Result<()> {
        if self.present_credits == 0 {
            self.scene_dirty = true;
            return Ok(());
        }
        self.scene_dirty = false;
        let mut plan = self.places.wm_latest.clone();
        let sw = (plan.w as u32).max(320);
        let sh = (plan.h as u32).max(240);
        let locked = plan.sas || plan.outbox.status == "staged";
        self.input_locked_flag.store(locked, Ordering::Release);

        // Whole-OS 6-room palette (synced between Flatland compositor, vm-dev, and Figments!)
        let theme = self.active_theme.clone();
        let pal = painter::palette_for(&theme);
        let bg_col = painter::rgba_to_f(pal.ground);
        self.flatland.set_solid_fill(&self.bg_content, &bg_col, &fmath::SizeU { width: sw, height: sh })?;

        // Re-create top bar surface if screen width changed (explicitly releasing old image!)
        if self.top_bar_surface.width != sw {
            let cid = self.id_gen.next_content_id();
            let new_surf = painter::CpuSurface::new(
                "hirsel-top-bar",
                sw,
                TOP_BAR_H,
                &self.flatland,
                cid,
                fland::BlendMode::Src,
            )
            .await?;
            self.flatland.set_content(&self.top_bar_transform, &new_surf.content_id)?;
            self.flatland.set_hit_regions(
                &self.top_bar_transform,
                &[fland::HitRegion {
                    region: fmath::RectF { x: 0.0, y: 0.0, width: sw as f32, height: TOP_BAR_H as f32 },
                    hit_test: fland::HitTestInteraction::Default,
                }],
            )?;
            let old = std::mem::replace(&mut self.top_bar_surface, new_surf);
            old.release(&self.flatland);
        }
        if locked {
            self.pointer_op = wm_input::PointerOp::Default;
            self.sys_menu_open = false;
        }
        let toast = self.powerbox_toast.clone();
        let menu_open = self.sys_menu_open;
        self.top_bar_surface
            .paint_with(|c| painter::paint_top_bar(c, &plan, &theme, &toast, menu_open));

        // ── LOCK-FIRST FAST PATH (SAS / Approval Ceremony) ──────────────────────
        // Attach full-screen dim, ceremony card, and topmost `SetInfiniteHitRegion`
        // input shield + clear auto-focus & claim root focus BEFORE touching any
        // untrusted pane or user-editable `wm` unit!
        if locked {
            self.flatland.replace_children(&self.layer_chrome, &[self.top_bar_transform])?;
            self.top_bar_attached = true;
            self.flatland.replace_children(&self.layer_popup, &[])?;
            self.sys_menu_attached = false;
            self.flatland.replace_children(&self.layer_drag_preview, &[])?;

            if let Some(ref cr) = plan.layout.ceremony {
                let cw = cr.w.max(240) as u32;
                let ch = cr.h.max(160) as u32;
                let need_alloc = self
                    .ceremony_surface
                    .as_ref()
                    .map(|s| s.width != cw || s.height != ch)
                    .unwrap_or(true);
                if need_alloc {
                    let cid = self.id_gen.next_content_id();
                    let surf = painter::CpuSurface::new(
                        "hirsel-ceremony",
                        cw,
                        ch,
                        &self.flatland,
                        cid,
                        fland::BlendMode::SrcOver,
                    )
                    .await?;
                    self.flatland.set_content(&self.ceremony_transform, &surf.content_id)?;
                    if let Some(old) = self.ceremony_surface.replace(surf) {
                        old.release(&self.flatland);
                    }
                }
                if let Some(ref surf) = self.ceremony_surface {
                    let host = SAS_HOSTS[self.sas_host_idx % SAS_HOSTS.len()];
                    let slen = self.sas_secret_input.len();
                    let stxt = self.sas_status.clone();
                    surf.paint_with(|c| painter::paint_ceremony_card(c, &plan, host, slen, &stxt));
                }
                // Full-screen dim scrim (0..sw, 0..sh) so even top bar cannot be clicked around during lock
                self.flatland.set_solid_fill(
                    &self.dim_content,
                    &rgba_f(0.04, 0.03, 0.02, 0.62),
                    &fmath::SizeU { width: sw, height: sh },
                )?;
                self.flatland.set_translation(&self.dim_transform, &fmath::Vec_ { x: 0, y: 0 })?;
                self.flatland.set_translation(
                    &self.ceremony_transform,
                    &fmath::Vec_ { x: cr.x as i32, y: cr.y as i32 },
                )?;
                self.flatland.replace_children(&self.layer_dim, &[self.dim_transform])?;
                self.flatland.replace_children(&self.layer_ceremony, &[self.ceremony_transform])?;
                self.flatland
                    .replace_children(&self.layer_input_shield, &[self.input_shield_transform])?;
                self.ceremony_attached = true;
            }
            self.apply_focus(&plan);
            self.present_credits = self.present_credits.saturating_sub(1);
            self.flatland.present(fland::PresentArgs {
                requested_presentation_time: Some(0),
                ..Default::default()
            })?;
            return Ok(());
        }

        // Unlocked: clear lockdown layers immediately
        self.flatland.replace_children(&self.layer_dim, &[])?;
        self.flatland.replace_children(&self.layer_ceremony, &[])?;
        self.flatland.replace_children(&self.layer_input_shield, &[])?;
        self.ceremony_attached = false;

        // Optional custom live-editable `/data/units/wm.hirsel` override (only when user customized `wm`)
        let custom_wm_layout = self.evaluate_wm_layout(&plan).await;
        self.wm_last_layout = custom_wm_layout.clone();

        // Build effective visible placement list from either custom `wm` override or pure-Hirsel `hirsel-wm`
        let effective_windows: Vec<places_client::PlacedWinJson> = if let Some(ref wl) = custom_wm_layout {
            let mut list = Vec::new();
            let mut z = 1u64;
            if let Some(r) = wl.figments {
                plan.layout.figments = RectJson { x: r.x as u64, y: r.y as u64, w: r.w as u64, h: r.h as u64 };
                list.push(places_client::PlacedWinJson {
                    id: "figments".into(),
                    domain: "figments".into(),
                    ws: plan.active_ws,
                    placement: "tiled".into(),
                    layer: "tiled".into(),
                    visible: true,
                    focused: plan.focused == "figments",
                    tabbed: false,
                    col: 0,
                    tab_idx: 0,
                    tab_count: 1,
                    x: r.x as u64,
                    y: r.y as u64,
                    w: r.w as u64,
                    h: r.h as u64,
                    z,
                });
                z += 1;
            }
            if let Some(r) = wl.vm_dev {
                plan.layout.vm_dev = Some(RectJson { x: r.x as u64, y: r.y as u64, w: r.w as u64, h: r.h as u64 });
                list.push(places_client::PlacedWinJson {
                    id: "vm_dev".into(),
                    domain: "vm_dev".into(),
                    ws: plan.active_ws,
                    placement: "tiled".into(),
                    layer: "tiled".into(),
                    visible: true,
                    focused: plan.focused == "vm_dev",
                    tabbed: false,
                    col: 1,
                    tab_idx: 0,
                    tab_count: 1,
                    x: r.x as u64,
                    y: r.y as u64,
                    w: r.w as u64,
                    h: r.h as u64,
                    z,
                });
                z += 1;
            }
            if let Some(r) = wl.activity {
                plan.layout.activity = Some(RectJson { x: r.x as u64, y: r.y as u64, w: r.w as u64, h: r.h as u64 });
                list.push(places_client::PlacedWinJson {
                    id: "activity".into(),
                    domain: "activity".into(),
                    ws: plan.active_ws,
                    placement: "tiled".into(),
                    layer: "tiled".into(),
                    visible: true,
                    focused: plan.focused == "activity",
                    tabbed: false,
                    col: 1,
                    tab_idx: 0,
                    tab_count: 1,
                    x: r.x as u64,
                    y: r.y as u64,
                    w: r.w as u64,
                    h: r.h as u64,
                    z,
                });
                z += 1;
            }
            if let Some(r) = wl.web {
                plan.layout.web = Some(RectJson { x: r.x as u64, y: r.y as u64, w: r.w as u64, h: r.h as u64 });
                list.push(places_client::PlacedWinJson {
                    id: "web_untrusted".into(),
                    domain: "web_untrusted".into(),
                    ws: plan.active_ws,
                    placement: "tiled".into(),
                    layer: "tiled".into(),
                    visible: true,
                    focused: plan.focused == "web_untrusted",
                    tabbed: false,
                    col: 1,
                    tab_idx: 0,
                    tab_count: 1,
                    x: r.x as u64,
                    y: r.y as u64,
                    w: r.w as u64,
                    h: r.h as u64,
                    z,
                });
                z += 1;
            }
            for (pid, r) in &wl.panes {
                list.push(places_client::PlacedWinJson {
                    id: pid.clone(),
                    domain: "native_unit".into(),
                    ws: plan.active_ws,
                    placement: "tiled".into(),
                    layer: "tiled".into(),
                    visible: true,
                    focused: plan.focused == *pid || self.focused_instance.as_deref() == Some(pid.as_str()),
                    tabbed: false,
                    col: 1,
                    tab_idx: 0,
                    tab_count: 1,
                    x: r.x as u64,
                    y: r.y as u64,
                    w: r.w as u64,
                    h: r.h as u64,
                    z,
                });
                z += 1;
            }
            list
        } else {
            let mut list: Vec<places_client::PlacedWinJson> =
                plan.windows.iter().filter(|w| w.visible && w.w > 0 && w.h > 0).cloned().collect();
            list.sort_by_key(|w| w.z);
            list
        };

        // Lazily spawn isolated Chromium Context #2 when web pane is visible
        if effective_windows.iter().any(|w| w.id == "web_untrusted") && self.untrusted_web.is_none() {
            if let Err(e) =
                self.launch_web_context("web_untrusted", "http://127.0.0.1:7712/untrusted").await
            {
                error!("Failed to launch untrusted Chromium context: {e:?}");
            }
        }

        let mut tiled_children: Vec<fland::TransformId> = Vec::new();
        let mut floating_children: Vec<fland::TransformId> = Vec::new();
        let mut fullscreen_children: Vec<fland::TransformId> = Vec::new();
        let mut tab_bar_children: Vec<fland::TransformId> = Vec::new();
        let mut chrome_children: Vec<fland::TransformId> = Vec::new();
        let mut popup_children: Vec<fland::TransformId> = Vec::new();
        let mut drag_children: Vec<fland::TransformId> = Vec::new();

        self.dev_attached = false;
        self.activity_attached = false;
        self.web_bar_attached = false;
        if let Some(ref mut fig) = self.figments_web {
            fig.attached = false;
        }
        if let Some(ref mut web) = self.untrusted_web {
            web.attached = false;
        }
        for p in self.instance_panes.values_mut() {
            p.attached = false;
        }
        for bs in self.browser_surfaces.values_mut() {
            bs.attached = false;
        }

        let mut new_hitboxes: Vec<flatland_ui::UiHitBox> = Vec::new();

        for pw in &effective_windows {
            let base_rect = RectJson { x: pw.x, y: pw.y, w: pw.w, h: pw.h };
            let r = self.apply_move_preview_offset(&pw.id, &base_rect);
            let is_floating = pw.layer == "floating";
            let bucket: &mut Vec<fland::TransformId> = match pw.layer.as_str() {
                "fullscreen" => &mut fullscreen_children,
                "floating" => &mut floating_children,
                _ => &mut tiled_children,
            };

            match pw.id.as_str() {
                "figments" => {
                    if let Some(ref mut fig) = self.figments_web {
                        let col = if plan.focused == "figments" {
                            painter::rgba_to_f(pal.cobalt)
                        } else {
                            painter::rgba_to_f(pal.line_strong)
                        };
                        self.flatland.set_viewport_properties(
                            &fig.viewport_content,
                            &fland::ViewportProperties {
                                logical_size: Some(fmath::SizeU {
                                    width: r.w.max(64) as u32,
                                    height: r.h.max(64) as u32,
                                }),
                                ..Default::default()
                            },
                        )?;
                        Self::place_border_and_inner(
                            &self.flatland,
                            &fig.border_transform,
                            &fig.border_content,
                            &fig.viewport_transform,
                            &r,
                            col,
                            is_floating,
                        )?;
                        Self::push_unique_transform(bucket, fig.border_transform);
                        Self::push_unique_transform(bucket, fig.viewport_transform);
                        fig.attached = true;
                    }
                }
                "vm_dev" => {
                    let rw = r.w.max(64) as u32;
                    let rh = r.h.max(64) as u32;
                    let need_alloc = self
                        .dev_surface
                        .as_ref()
                        .map(|s| s.width != rw || s.height != rh)
                        .unwrap_or(true);
                    if need_alloc {
                        let cid = self.id_gen.next_content_id();
                        let surf = painter::CpuSurface::new(
                            "hirsel-shell-pane",
                            rw,
                            rh,
                            &self.flatland,
                            cid,
                            fland::BlendMode::Src,
                        )
                        .await?;
                        self.flatland.set_content(&self.dev_transform, &surf.content_id)?;
                        if let Some(old) = self.dev_surface.replace(surf) {
                            old.release(&self.flatland);
                        }
                    }
                    let cols = (rw.saturating_sub(32) / 8).max(24) as usize;
                    let rows = (rh.saturating_sub(84) / 15).max(8) as usize;
                    self.dev_vt.resize(cols, rows);
                    let shell_cols = painter::shell_cols_for_width(rw);
                    self.shell_state.reflow_for_cols(shell_cols);
                    if let Some(ref surf) = self.dev_surface {
                        surf.paint_with(|c| {
                            painter::paint_shell_pane(c, &plan, &theme, &self.shell_state, self.vm_ready)
                        });
                    }
                    let col = if plan.focused == "vm_dev" {
                        painter::rgba_to_f(pal.sap)
                    } else {
                        painter::rgba_to_f(pal.line_strong)
                    };
                    Self::place_border_and_inner(
                        &self.flatland,
                        &self.dev_border_transform,
                        &self.dev_border_content,
                        &self.dev_transform,
                        &r,
                        col,
                        is_floating,
                    )?;
                    Self::push_unique_transform(bucket, self.dev_border_transform);
                    Self::push_unique_transform(bucket, self.dev_transform);
                    self.dev_attached = true;
                }
                "activity" => {
                    let rw = r.w.max(64) as u32;
                    let rh = r.h.max(64) as u32;
                    let need_alloc = self
                        .activity_surface
                        .as_ref()
                        .map(|s| s.width != rw || s.height != rh)
                        .unwrap_or(true);
                    if need_alloc {
                        let cid = self.id_gen.next_content_id();
                        let surf = painter::CpuSurface::new(
                            "hirsel-activity",
                            rw,
                            rh,
                            &self.flatland,
                            cid,
                            fland::BlendMode::Src,
                        )
                        .await?;
                        self.flatland.set_content(&self.activity_transform, &surf.content_id)?;
                        if let Some(old) = self.activity_surface.replace(surf) {
                            old.release(&self.flatland);
                        }
                    }
                    if let Some(ref surf) = self.activity_surface {
                        surf.paint_with(|c| {
                            painter::paint_activity_pane(
                                c,
                                &plan,
                                &theme,
                                &self.activity.latest,
                                &self.app_registry.activity_view,
                            )
                        });
                    }
                    let col = if plan.focused == "activity" {
                        painter::rgba_to_f(pal.cobalt)
                    } else {
                        painter::rgba_to_f(pal.line_strong)
                    };
                    Self::place_border_and_inner(
                        &self.flatland,
                        &self.activity_border_transform,
                        &self.activity_border_content,
                        &self.activity_transform,
                        &r,
                        col,
                        is_floating,
                    )?;
                    Self::push_unique_transform(bucket, self.activity_border_transform);
                    Self::push_unique_transform(bucket, self.activity_transform);
                    self.activity_attached = true;
                }
                "web_untrusted" => {
                    if let Some(ref mut web) = self.untrusted_web {
                        let col = if plan.focused == "web_untrusted" {
                            painter::rgba_to_f(pal.ochre)
                        } else {
                            painter::rgba_to_f(pal.line_strong)
                        };
                        let wb_w = r.w.max(64) as u32;
                        let need_bar = self
                            .web_bar_surface
                            .as_ref()
                            .map(|s| s.width != wb_w)
                            .unwrap_or(true);
                        if need_bar {
                            let cid = self.id_gen.next_content_id();
                            let surf = painter::CpuSurface::new(
                                "hirsel-web-origin-bar",
                                wb_w,
                                WEB_BAR_H,
                                &self.flatland,
                                cid,
                                fland::BlendMode::Src,
                            )
                            .await?;
                            self.flatland.set_content(&self.web_bar_transform, &surf.content_id)?;
                            if let Some(old) = self.web_bar_surface.replace(surf) {
                                old.release(&self.flatland);
                            }
                        }
                        if let Some(ref surf) = self.web_bar_surface {
                            let orig = self.untrusted_origin.clone();
                            let foc = plan.focused == "web_untrusted";
                            surf.paint_with(|c| painter::paint_web_origin_bar(c, &theme, &orig, foc));
                        }
                        let inner_h = (r.h as u32).saturating_sub(WEB_BAR_H).max(64);
                        self.flatland.set_viewport_properties(
                            &web.viewport_content,
                            &fland::ViewportProperties {
                                logical_size: Some(fmath::SizeU { width: wb_w, height: inner_h }),
                                ..Default::default()
                            },
                        )?;
                        Self::place_border_and_inner(
                            &self.flatland,
                            &web.border_transform,
                            &web.border_content,
                            &web.viewport_transform,
                            &r,
                            col,
                            is_floating,
                        )?;
                        self.flatland.set_translation(
                            &self.web_bar_transform,
                            &fmath::Vec_ { x: r.x as i32, y: r.y as i32 },
                        )?;
                        self.flatland.set_hit_regions(
                            &self.web_bar_transform,
                            &[fland::HitRegion {
                                region: fmath::RectF {
                                    x: 0.0,
                                    y: 0.0,
                                    width: wb_w as f32,
                                    height: WEB_BAR_H as f32,
                                },
                                hit_test: fland::HitTestInteraction::Default,
                            }],
                        )?;
                        self.flatland.set_translation(
                            &web.viewport_transform,
                            &fmath::Vec_ { x: r.x as i32, y: r.y as i32 + WEB_BAR_H as i32 },
                        )?;
                        Self::push_unique_transform(bucket, web.border_transform);
                        Self::push_unique_transform(bucket, self.web_bar_transform);
                        Self::push_unique_transform(bucket, web.viewport_transform);
                        self.web_bar_attached = true;
                        web.attached = true;
                    }
                }
                inst_id => {
                    let Some(inst) = self.instances.get(inst_id).cloned() else {
                        continue;
                    };
                    if inst.target != instances::RenderTarget::Flatland {
                        continue;
                    }
                    let rw = r.w.max(64) as u32;
                    let rh = r.h.max(64) as u32;
                    if !self.instance_panes.contains_key(inst_id) {
                        let border_transform = self.id_gen.next_transform_id();
                        let border_content = self.id_gen.next_content_id();
                        let transform = self.id_gen.next_transform_id();
                        self.flatland.create_transform(&border_transform)?;
                        self.flatland.create_filled_rect(&border_content)?;
                        self.flatland.set_content(&border_transform, &border_content)?;
                        self.flatland.create_transform(&transform)?;
                        self.instance_panes.insert(
                            inst_id.to_string(),
                            InstancePaneSurface {
                                border_transform,
                                border_content,
                                transform,
                                surface: None,
                                attached: false,
                            },
                        );
                    }
                    let need_alloc = self
                        .instance_panes
                        .get(inst_id)
                        .and_then(|p| p.surface.as_ref())
                        .map(|s| s.width != rw || s.height != rh)
                        .unwrap_or(true);
                    if need_alloc {
                        let cid = self.id_gen.next_content_id();
                        let surf = painter::CpuSurface::new(
                            &format!("hirsel-ui-{inst_id}"),
                            rw,
                            rh,
                            &self.flatland,
                            cid,
                            fland::BlendMode::Src,
                        )
                        .await?;
                        if let Some(p) = self.instance_panes.get_mut(inst_id) {
                            self.flatland.set_content(&p.transform, &surf.content_id)?;
                            if let Some(old) = p.surface.replace(surf) {
                                old.release(&self.flatland);
                            }
                        }
                    }
                    let is_focused = plan.focused == inst_id
                        || self.focused_instance.as_deref() == Some(inst_id);
                    let mut pane_surfaces: Vec<flatland_ui::SurfaceSlot> = Vec::new();
                    let rect_lr = instances::LayoutRect {
                        x: r.x as i32,
                        y: r.y as i32,
                        w: rw as i32,
                        h: rh as i32,
                    };
                    if let Some(p) = self.instance_panes.get(inst_id)
                        && let Some(ref surf) = p.surface
                    {
                        let mut out_opt = None;
                        surf.paint_with(|c| {
                            out_opt = Some(flatland_ui::paint_instance_pane(
                                c,
                                rect_lr,
                                &inst,
                                &self.instances,
                                is_focused,
                                &theme,
                            ));
                        });
                        if let Some(out) = out_opt {
                            new_hitboxes.extend(out.hitboxes);
                            pane_surfaces.extend(out.surfaces);
                        }
                        let col = if is_focused {
                            painter::rgba_to_f(pal.cobalt)
                        } else {
                            painter::rgba_to_f(pal.line_strong)
                        };
                        Self::place_border_and_inner(
                            &self.flatland,
                            &p.border_transform,
                            &p.border_content,
                            &p.transform,
                            &r,
                            col,
                            is_floating,
                        )?;
                        Self::push_unique_transform(bucket, p.border_transform);
                        Self::push_unique_transform(bucket, p.transform);
                    }
                    if let Some(p) = self.instance_panes.get_mut(inst_id) {
                        p.attached = true;
                    }
                    // Attach embedded browser surfaces inside the SAME layer bucket as their host pane!
                    for slot in pane_surfaces {
                        if slot.kind == "browser" && slot.w >= 64 && slot.h >= 64 {
                            if self
                                .ensure_browser_surface(
                                    &slot.surface_id,
                                    &slot.url,
                                    slot.w as u32,
                                    slot.h as u32,
                                )
                                .await
                                .unwrap_or(false)
                                && let Some(bs) = self.browser_surfaces.get_mut(&slot.surface_id)
                            {
                                let _ = self.flatland.set_viewport_properties(
                                    &bs.viewport_content,
                                    &fland::ViewportProperties {
                                        logical_size: Some(fmath::SizeU {
                                            width: slot.w as u32,
                                            height: slot.h as u32,
                                        }),
                                        ..Default::default()
                                    },
                                );
                                let _ = self.flatland.set_translation(
                                    &bs.viewport_transform,
                                    &fmath::Vec_ { x: slot.x, y: slot.y },
                                );
                                Self::push_unique_transform(bucket, bs.viewport_transform);
                                bs.attached = true;
                            }
                        }
                    }
                }
            }
        }
        self.ui_hitboxes = new_hitboxes;

        // Column Tab Bars (`plan.tab_bars`) into `layer_tab_bars` (only when not using legacy custom `wm` override)
        if custom_wm_layout.is_none() {
            for tb in &plan.tab_bars {
                let tw = tb.w.max(64) as u32;
                let th = tb.h.max(20) as u32;
                if !self.tab_bar_surfaces.contains_key(&tb.col) {
                    let transform = self.id_gen.next_transform_id();
                    self.flatland.create_transform(&transform)?;
                    self.tab_bar_surfaces.insert(
                        tb.col,
                        TabBarSurface { transform, surface: None },
                    );
                }
                let need_alloc = self
                    .tab_bar_surfaces
                    .get(&tb.col)
                    .and_then(|s| s.surface.as_ref())
                    .map(|s| s.width != tw || s.height != th)
                    .unwrap_or(true);
                if need_alloc {
                    let cid = self.id_gen.next_content_id();
                    let surf = painter::CpuSurface::new(
                        &format!("hirsel-tab-bar-{}", tb.col),
                        tw,
                        th,
                        &self.flatland,
                        cid,
                        fland::BlendMode::Src,
                    )
                    .await?;
                    if let Some(tbs) = self.tab_bar_surfaces.get_mut(&tb.col) {
                        self.flatland.set_content(&tbs.transform, &surf.content_id)?;
                        if let Some(old) = tbs.surface.replace(surf) {
                            old.release(&self.flatland);
                        }
                    }
                }
                if let Some(tbs) = self.tab_bar_surfaces.get(&tb.col) {
                    if let Some(ref surf) = tbs.surface {
                        surf.paint_with(|c| painter::paint_tab_bar(c, tb, &theme));
                    }
                    self.flatland.set_translation(
                        &tbs.transform,
                        &fmath::Vec_ { x: tb.x as i32, y: tb.y as i32 },
                    )?;
                    self.flatland.set_hit_regions(
                        &tbs.transform,
                        &[fland::HitRegion {
                            region: fmath::RectF {
                                x: 0.0,
                                y: 0.0,
                                width: tw as f32,
                                height: th as f32,
                            },
                            hit_test: fland::HitTestInteraction::Default,
                        }],
                    )?;
                    Self::push_unique_transform(&mut tab_bar_children, tbs.transform);
                }
            }
        }

        // Top Bar into `layer_chrome`
        chrome_children.push(self.top_bar_transform);
        self.top_bar_attached = true;

        // macOS-style System Menu dropdown into `layer_popup`
        if self.sys_menu_open {
            if self.sys_menu_surface.is_none() {
                let cid = self.id_gen.next_content_id();
                let surf = painter::CpuSurface::new(
                    "hirsel-sys-menu",
                    painter::SYS_MENU_W,
                    painter::SYS_MENU_H,
                    &self.flatland,
                    cid,
                    fland::BlendMode::SrcOver,
                )
                .await?;
                self.flatland.set_content(&self.sys_menu_transform, &surf.content_id)?;
                self.sys_menu_surface = Some(surf);
            }
            if let Some(ref surf) = self.sys_menu_surface {
                surf.paint_with(|c| painter::paint_system_menu(c, &theme));
            }
            self.flatland.set_translation(
                &self.sys_menu_transform,
                &fmath::Vec_ { x: painter::SYS_MENU_X, y: painter::SYS_MENU_Y },
            )?;
            self.flatland.set_infinite_hit_region(
                &self.sys_menu_transform,
                fland::HitTestInteraction::Default,
            )?;
            popup_children.push(self.sys_menu_transform);
            self.sys_menu_attached = true;
        } else {
            let _ = self.flatland.set_hit_regions(&self.sys_menu_transform, &[]);
            self.sys_menu_attached = false;
        }

        // Translucent outline drag-resize preview into `layer_drag_preview`
        if let wm_input::PointerOp::ResizeFloating { cur_x, cur_y, cur_w, cur_h, .. } =
            self.pointer_op
        {
            let mut fill = painter::rgba_to_f(pal.cobalt);
            fill.alpha = 0.24;
            self.flatland.set_solid_fill(
                &self.drag_preview_content,
                &fill,
                &fmath::SizeU { width: cur_w.max(64) as u32, height: cur_h.max(64) as u32 },
            )?;
            self.flatland.set_translation(
                &self.drag_preview_transform,
                &fmath::Vec_ { x: cur_x.max(0), y: cur_y.max(TOP_BAR_H as i32) },
            )?;
            drag_children.push(self.drag_preview_transform);
        }

        // Atomic Z-order bucket commits via `ReplaceChildren`
        self.flatland.replace_children(&self.layer_tiled, &tiled_children)?;
        self.flatland.replace_children(&self.layer_tab_bars, &tab_bar_children)?;
        self.flatland.replace_children(&self.layer_floating, &floating_children)?;
        self.flatland.replace_children(&self.layer_fullscreen, &fullscreen_children)?;
        self.flatland.replace_children(&self.layer_chrome, &chrome_children)?;
        self.flatland.replace_children(&self.layer_popup, &popup_children)?;
        self.flatland.replace_children(&self.layer_drag_preview, &drag_children)?;

        // Enforce focus strictly according to pure-Hirsel hirsel-wm!
        self.apply_focus(&plan);

        // Single atomic Flatland commit (consuming 1 present credit)
        self.present_credits = self.present_credits.saturating_sub(1);
        self.flatland.present(fland::PresentArgs {
            requested_presentation_time: Some(0),
            ..Default::default()
        })?;
        Ok(())
    }

    pub(super) fn apply_focus(&self, plan: &ScenePlan) {
        let locked = plan.sas || plan.outbox.status == "staged";
        let child_ref: Option<&fviews::ViewRef> = if locked {
            None
        } else {
            match plan.focused.as_str() {
                "trusted_chrome" | "vm_dev" | "activity" | "" => None,
                "figments" => self.figments_web.as_ref().and_then(|w| w.view_ref.as_ref()),
                "web_untrusted" => self.untrusted_web.as_ref().and_then(|w| w.view_ref.as_ref()),
                other => {
                    let prefix = format!("{other}::");
                    self.browser_surfaces
                        .iter()
                        .find(|(k, bs)| bs.attached && (k.as_str() == other || k.starts_with(&prefix)))
                        .and_then(|(_, bs)| bs.view_ref.as_ref())
                }
            }
        };

        if let Some(vr) = child_ref {
            if let Ok(dup) = vr.reference.duplicate_handle(zx::Rights::SAME_RIGHTS) {
                let fut = self.view_focuser.set_auto_focus(fviews::FocuserSetAutoFocusRequest {
                    view_ref: Some(fviews::ViewRef { reference: dup }),
                    ..Default::default()
                });
                fasync::Task::local(async move {
                    let _ = fut.await;
                })
                .detach();
            }
            if let Ok(dup2) = vr.reference.duplicate_handle(zx::Rights::SAME_RIGHTS) {
                let fut = self.view_focuser.request_focus(fviews::ViewRef { reference: dup2 });
                fasync::Task::local(async move {
                    let _ = fut.await;
                })
                .detach();
            }
        } else {
            // Clear auto-focus BEFORE reclaiming root focus so Scenic never fights us!
            let clear_fut =
                self.view_focuser.set_auto_focus(fviews::FocuserSetAutoFocusRequest::default());
            let focuser = self.view_focuser.clone();
            let root_dup = self.root_view_ref.reference.duplicate_handle(zx::Rights::SAME_RIGHTS).ok();
            fasync::Task::local(async move {
                let _ = clear_fut.await;
                if let Some(dup) = root_dup {
                    let _ = focuser.request_focus(fviews::ViewRef { reference: dup }).await;
                }
            })
            .detach();
        }
    }


}
