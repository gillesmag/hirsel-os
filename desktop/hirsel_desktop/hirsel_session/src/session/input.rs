use super::*;
use crate::flatland_ui;
use crate::instances;
use crate::painter;
use crate::places_client;
use crate::script;
use crate::wm_input;
use fidl_fuchsia_input as finput;
use fidl_fuchsia_ui_input3 as finput3;
use fidl_fuchsia_ui_pointer as fptr;
use fidl_fuchsia_ui_views as fviews;
use fuchsia_async as fasync;
use fuchsia_component::client::connect_to_protocol;
use futures::StreamExt;
use futures::channel::mpsc::UnboundedSender;
use log::{info, warn};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

impl HirselShell {
    pub(super) async fn handle_mouse_click(&mut self, x: f32, y: f32) {
                let scale = (self.settings.ui_scale_pct as f32) / 100.0;
                let x = x / scale;
                let y = y / scale;
                let plan = self.places.wm_latest.clone();
                // 1. If ceremony or SAS is active, handle clicks inside the modal buttons ONLY!
                if let Some(ref cr) = plan.layout.ceremony {
                    let rx = x - cr.x as f32;
                    let ry = y - cr.y as f32;
                    let by = (cr.h as f32) - 62.0;
                    if ry >= by && ry <= by + 40.0 {
                        if rx >= 18.0 && rx <= 262.0 {
                            if plan.outbox.status == "staged" {
                                let _ = self.tx.unbounded_send(ShellMsg::ApprovePending { reply: None });
                            } else {
                                let _ = self.tx.unbounded_send(ShellMsg::DevKeyEnter);
                            }
                            return;
                        } else if rx >= 276.0 && rx <= 542.0 {
                            let cmd = if plan.outbox.status == "staged" { "DENY" } else { "CLOSE_SAS" };
                            let _ = self.tx.unbounded_send(ShellMsg::WmCommand {
                                cmd: cmd.into(),
                                reply: None,
                            });
                            return;
                        }
                    }
                    return;
                }
                // 1b. If macOS-style System Menu dropdown is open, handle menu item or dismiss!
                if self.sys_menu_open {
                    if let Some(action) = painter::system_menu_hit(x, y) {
                        self.sys_menu_open = false;
                        match action {
                            painter::SysMenuAction::Settings => {
                                let _ = self.tx.unbounded_send(ShellMsg::ToggleSettingsUi);
                            }
                            painter::SysMenuAction::Activity => {
                                let _ = self.tx.unbounded_send(ShellMsg::WmCommand {
                                    cmd: "TOGGLE_ACTIVITY".into(),
                                    reply: None,
                                });
                                let _ = self.tx.unbounded_send(ShellMsg::ActivityTick);
                            }
                            painter::SysMenuAction::Shell => {
                                let _ = self.tx.unbounded_send(ShellMsg::WmCommand {
                                    cmd: "TOGGLE_DEV".into(),
                                    reply: None,
                                });
                            }
                            painter::SysMenuAction::Restart => {
                                let _ = self.tx.unbounded_send(ShellMsg::PowerAction {
                                    action: "reboot",
                                });
                            }
                            painter::SysMenuAction::Shutdown => {
                                let _ = self.tx.unbounded_send(ShellMsg::PowerAction {
                                    action: "poweroff",
                                });
                            }
                        }
                        let _ = self.apply_scene().await;
                        return;
                    }
                    // Clicking `hirsel` pill again or anywhere outside closes the menu
                    self.sys_menu_open = false;
                    let _ = self.apply_scene().await;
                    if x >= 10.0 && x < 88.0 && y < TOP_BAR_H as f32 {
                        return;
                    }
                    if y >= TOP_BAR_H as f32 {
                        return;
                    }
                }
                // 2. Floating Top Bar capsule pill clicks (y < TOP_BAR_H)
                if y < TOP_BAR_H as f32 {
                    if x >= 10.0 && x < 88.0 {
                        self.sys_menu_open = !self.sys_menu_open;
                        let _ = self.apply_scene().await;
                        return;
                    }
                    for p in script::top_bar_left_pills() {
                        if x >= p.x as f32 && x < (p.x + p.w) as f32 {
                            let _ = self.tx.unbounded_send(ShellMsg::WmCommand {
                                cmd: p.action.to_string(),
                                reply: None,
                            });
                            if p.id == "pill-activity" {
                                let _ = self.tx.unbounded_send(ShellMsg::ActivityTick);
                            }
                            return;
                        }
                    }
                    if let Some(ws_num) = painter::top_bar_ws_hit(x, y) {
                        let _ = self.tx.unbounded_send(ShellMsg::WmCommand {
                            cmd: format!("WS_SWITCH {ws_num}"),
                            reply: None,
                        });
                        return;
                    }
                    if x >= (plan.w as f32) - 62.0 {
                        let _ = self.tx.unbounded_send(ShellMsg::ToggleSettingsUi);
                    } else if x >= (plan.w as f32) - 180.0 && x < (plan.w as f32) - 62.0 {
                        let cmd = if plan.agent_conn { "REVOKE" } else { "RESTORE" };
                        let _ = self.tx.unbounded_send(ShellMsg::WmCommand {
                            cmd: cmd.into(),
                            reply: None,
                        });
                    }
                    return;
                }
                // 2a. Column Tab Bar clicks (`plan.tab_bars`) -> SELECT_TAB <col> <idx>
                for tb in &plan.tab_bars {
                    if x >= tb.x as f32
                        && x < (tb.x + tb.w) as f32
                        && y >= tb.y as f32
                        && y < (tb.y + tb.h) as f32
                    {
                        if let Some(idx) =
                            painter::tab_bar_hit_index(x - tb.x as f32, tb.w, tb.tabs.len())
                        {
                            let _ = self.tx.unbounded_send(ShellMsg::WmCommand {
                                cmd: format!("SELECT_TAB {} {}", tb.col, idx),
                                reply: None,
                            });
                        }
                        return;
                    }
                }

                // 2b. Topmost Floating Windows (outer-edge resize grab, widget clicks, titlebar drag/fullscreen, focus)
                let mut floating_wins: Vec<places_client::PlacedWinJson> = plan
                    .windows
                    .iter()
                    .filter(|w| w.visible && w.layer == "floating" && w.w > 0 && w.h > 0)
                    .cloned()
                    .collect();
                floating_wins.sort_by_key(|w| std::cmp::Reverse(w.z));
                for fw in &floating_wins {
                    let edges = wm_input::hit_floating_resize_edges(
                        x,
                        y,
                        fw.x as f32,
                        fw.y as f32,
                        fw.w as f32,
                        fw.h as f32,
                    );
                    if edges.any() {
                        let _ = self.places.send_wm(&format!("FOCUS {}", fw.id)).await;
                        self.sync_focused_instance_from_plan(&self.places.wm_latest.clone());
                        self.pointer_op = wm_input::PointerOp::ResizeFloating {
                            win_id: fw.id.clone(),
                            edges,
                            start_x: x,
                            start_y: y,
                            orig_x: fw.x as i32,
                            orig_y: fw.y as i32,
                            orig_w: fw.w as i32,
                            orig_h: fw.h as i32,
                            cur_x: fw.x as i32,
                            cur_y: fw.y as i32,
                            cur_w: fw.w as i32,
                            cur_h: fw.h as i32,
                        };
                        let _ = self.apply_scene().await;
                        return;
                    }
                    if x >= fw.x as f32
                        && x < (fw.x + fw.w) as f32
                        && y >= fw.y as f32
                        && y < (fw.y + fw.h) as f32
                    {
                        // Check interactive `ui@1` hitboxes belonging to this floating window first!
                        if let Some(hb) = self
                            .ui_hitboxes
                            .iter()
                            .rev()
                            .find(|h| h.instance_id == fw.id && h.contains(x, y))
                            .cloned()
                        {
                            self.handle_ui_hitbox_click(hb, x).await;
                            return;
                        }
                        let title_h = match fw.id.as_str() {
                            "vm_dev" | "activity" => 32.0,
                            "web_untrusted" => WEB_BAR_H as f32,
                            _ => 26.0,
                        };
                        let ry = y - fw.y as f32;
                        let _ = self.places.send_wm(&format!("FOCUS {}", fw.id)).await;
                        self.sync_focused_instance_from_plan(&self.places.wm_latest.clone());
                        if ry < title_h {
                            if self.check_title_double_click(&fw.id, x, y) {
                                let _ = self.tx.unbounded_send(ShellMsg::WmCommand {
                                    cmd: format!("TOGGLE_FULLSCREEN {}", fw.id),
                                    reply: None,
                                });
                            } else {
                                self.pointer_op = wm_input::PointerOp::MoveFloating {
                                    win_id: fw.id.clone(),
                                    start_x: x,
                                    start_y: y,
                                    orig_x: fw.x as i32,
                                    orig_y: fw.y as i32,
                                    orig_w: fw.w as u32,
                                    orig_h: fw.h as u32,
                                    cur_x: fw.x as i32,
                                    cur_y: fw.y as i32,
                                    moved: false,
                                };
                            }
                        } else {
                            self.last_title_click = None;
                            if fw.id == "activity" && ry >= 132.0 {
                                let row_idx = ((ry - 132.0) / 22.0) as usize;
                                self.activity.select_index(row_idx);
                            }
                        }
                        let _ = self.apply_scene().await;
                        return;
                    }
                }

                // 2c. Click inside any tiled/fullscreen Flatland `ui@1` instance interactive widget hitbox!
                if let Some(hb) = self.ui_hitboxes.iter().rev().find(|h| h.contains(x, y)).cloned() {
                    self.handle_ui_hitbox_click(hb, x).await;
                    return;
                }

                // 3. Click inside any visible tiled/fullscreen window -> focus (+ titlebar double-click fullscreen)
                let mut normal_wins: Vec<places_client::PlacedWinJson> = plan
                    .windows
                    .iter()
                    .filter(|w| w.visible && w.layer != "floating" && w.w > 0 && w.h > 0)
                    .cloned()
                    .collect();
                normal_wins.sort_by_key(|w| std::cmp::Reverse(w.z));
                for w in &normal_wins {
                    if x >= w.x as f32
                        && x < (w.x + w.w) as f32
                        && y >= w.y as f32
                        && y < (w.y + w.h) as f32
                    {
                        let ry = y - w.y as f32;
                        let title_h = match w.id.as_str() {
                            "vm_dev" | "activity" => 32.0,
                            "web_untrusted" => WEB_BAR_H as f32,
                            "figments" => 0.0,
                            _ => 26.0,
                        };
                        if title_h > 0.0 && ry < title_h {
                            if self.check_title_double_click(&w.id, x, y) {
                                let _ = self.tx.unbounded_send(ShellMsg::WmCommand {
                                    cmd: format!("TOGGLE_FULLSCREEN {}", w.id),
                                    reply: None,
                                });
                                return;
                            }
                        } else {
                            self.last_title_click = None;
                            if w.id == "activity" && ry >= 132.0 {
                                let row_idx = ((ry - 132.0) / 22.0) as usize;
                                self.activity.select_index(row_idx);
                            }
                        }
                        let _ = self.tx.unbounded_send(ShellMsg::WmCommand {
                            cmd: format!("FOCUS {}", w.id),
                            reply: None,
                        });
                        return;
                    }
                }
                self.last_title_click = None;
    }

    pub(super) async fn handle_mouse_move(&mut self, x: f32, y: f32) {
                if !self.pointer_op.is_active() {
                    return;
                }
                let plan = &self.places.wm_latest;
                if plan.sas || plan.outbox.status == "staged" {
                    self.pointer_op = wm_input::PointerOp::Default;
                    return;
                }
                let scale = (self.settings.ui_scale_pct as f32) / 100.0;
                let lx = x / scale;
                let ly = y / scale;
                self.pointer_op.update_motion(
                    lx,
                    ly,
                    TOP_BAR_H as i32,
                    plan.w as i32,
                    plan.h as i32,
                );
                let _ = self.apply_scene().await;
    }

    pub(super) async fn handle_mouse_up(&mut self, x: f32, y: f32) {
                if !self.pointer_op.is_active() {
                    return;
                }
                let scale = (self.settings.ui_scale_pct as f32) / 100.0;
                let lx = x / scale;
                let ly = y / scale;
                let plan = self.places.wm_latest.clone();
                self.pointer_op.update_motion(
                    lx,
                    ly,
                    TOP_BAR_H as i32,
                    plan.w as i32,
                    plan.h as i32,
                );
                let op = std::mem::replace(&mut self.pointer_op, wm_input::PointerOp::Default);
                if !(plan.sas || plan.outbox.status == "staged") {
                    self.commit_pointer_op(op).await;
                } else {
                    let _ = self.apply_scene().await;
                }
    }

    pub(super) async fn handle_mouse_exit(&mut self) {
                if !self.pointer_op.is_active() {
                    return;
                }
                let locked = self.places.wm_latest.sas
                    || self.places.wm_latest.outbox.status == "staged";
                let op = std::mem::replace(&mut self.pointer_op, wm_input::PointerOp::Default);
                if !locked {
                    // Scenic clears mouse latch before zero-button release over child Chromium views,
                    // delivering EXITED instead of a release sample — commit the last valid rect cleanly!
                    self.commit_pointer_op(op).await;
                } else {
                    let _ = self.apply_scene().await;
                }
    }

    pub(super) async fn handle_sas_cycle_host(&mut self) {
                if self.places.wm_latest.sas && self.places.wm_latest.outbox.status != "staged" {
                    self.sas_host_idx = (self.sas_host_idx + 1) % SAS_HOSTS.len();
                    self.sas_status.clear();
                    let _ = self.apply_scene().await;
                }
    }

    pub(super) async fn handle_dev_key_char(&mut self, ch: char) {
                // Never leak keystrokes into shell or instances while an Approval Ceremony is staged!
                if self.places.wm_latest.outbox.status == "staged" {
                    return;
                }
                if self.places.wm_latest.sas {
                    if self.sas_secret_input.len() < 128 {
                        self.sas_secret_input.push(ch);
                        let _ = self.apply_scene().await;
                    }
                } else if let Some(ref inst_id) = self.focused_instance.clone()
                    && let Some(inst) = self.instances.get_mut(inst_id)
                    && let Some(field) = inst.focused_field.clone()
                {
                    let draft = inst.input_drafts.entry(field).or_default();
                    if draft.len() < 512 {
                        draft.push(ch);
                        let _ = self.apply_scene().await;
                    }
                } else if self.places.wm_latest.focused == "vm_dev" && self.shell_state.input.len() < 160 {
                    self.shell_state.input.push(ch);
                    if self.dev_attached {
                        let _ = self.apply_scene().await;
                    }
                } else if self.places.wm_latest.focused == "activity" {
                    match ch {
                        'r' | 'R' => {
                            let _ = self.collect_activity().await;
                            let _ = self.run_live_app("activity").await;
                            let _ = self.apply_scene().await;
                        }
                        's' | 'S' => {
                            self.activity.cycle_sort();
                            let _ = self.apply_scene().await;
                        }
                        'k' | 'K' => {
                            if let Some(p) = self.activity.selected_process().cloned() {
                                if p.restartable {
                                    let _ = self.restart_place(&p.name).await;
                                }
                            }
                        }
                        _ => {}
                    }
                }
    }

    pub(super) async fn handle_dev_key_backspace(&mut self) {
                if self.places.wm_latest.outbox.status == "staged" {
                    return;
                }
                if self.places.wm_latest.sas {
                    self.sas_secret_input.pop();
                    let _ = self.apply_scene().await;
                } else if let Some(ref inst_id) = self.focused_instance.clone()
                    && let Some(inst) = self.instances.get_mut(inst_id)
                    && let Some(field) = inst.focused_field.clone()
                {
                    if let Some(draft) = inst.input_drafts.get_mut(&field) {
                        draft.pop();
                        let _ = self.apply_scene().await;
                    }
                } else if self.places.wm_latest.focused == "vm_dev" {
                    self.shell_state.input.pop();
                    if self.dev_attached {
                        let _ = self.apply_scene().await;
                    }
                }
    }

    pub(super) async fn handle_dev_key_enter(&mut self) {
                if self.places.wm_latest.outbox.status == "staged" {
                    // 750ms arming delay on keyboard Enter so an in-flight Enter keystroke
                    // cannot accidentally approve a freshly popped Approval Ceremony!
                    let armed = self
                        .ceremony_presented_at
                        .map(|t| t.elapsed() >= std::time::Duration::from_millis(750))
                        .unwrap_or(true);
                    if armed {
                        let _ = self.tx.unbounded_send(ShellMsg::ApprovePending { reply: None });
                    }
                } else if self.places.wm_latest.sas && !self.sas_secret_input.is_empty() {
                    let host = SAS_HOSTS[self.sas_host_idx % SAS_HOSTS.len()];
                    let secret = std::mem::take(&mut self.sas_secret_input);
                    match egress_store_secret(&self.egress, host, &secret, true).await {
                        Ok((200, _)) => {
                            self.sas_status = format!("SEALED OK -> {host} (egress_gw.cm FIDL)");
                        }
                        Ok((code, _)) => {
                            self.sas_status = format!("SEAL FAILED HTTP {code}");
                        }
                        Err(e) => {
                            self.sas_status = format!("SEAL FIDL ERR: {e}");
                        }
                    }
                    let _ = self.apply_scene().await;
                } else if let Some(ref inst_id) = self.focused_instance.clone()
                    && let Some(inst) = self.instances.get(inst_id).cloned()
                    && let Some(field) = inst.focused_field.clone()
                {
                    let val = inst.input_drafts.get(&field).cloned().unwrap_or_default();
                    let action = inst.focused_action.as_deref().unwrap_or("submit");
                    let _ = self.dispatch_instance_event(inst_id, action, &field, &val).await;
                } else if self.places.wm_latest.focused == "vm_dev" && !self.shell_state.input.trim().is_empty() {
                    let cmd = std::mem::take(&mut self.shell_state.input);
                    let _ = self.exec_shell_cmd(&cmd).await;
                }
    }

    pub(super) async fn handle_key_up(&mut self) {
                if self.places.wm_latest.focused == "vm_dev" {
                    self.shell_state.history_up();
                    if self.dev_attached {
                        let _ = self.apply_scene().await;
                    }
                } else if self.places.wm_latest.focused == "activity" {
                    self.activity.select_delta(-1);
                    if self.activity_attached {
                        let _ = self.apply_scene().await;
                    }
                }
    }

    pub(super) async fn handle_key_down(&mut self) {
                if self.places.wm_latest.focused == "vm_dev" {
                    self.shell_state.history_down();
                    if self.dev_attached {
                        let _ = self.apply_scene().await;
                    }
                } else if self.places.wm_latest.focused == "activity" {
                    self.activity.select_delta(1);
                    if self.activity_attached {
                        let _ = self.apply_scene().await;
                    }
                }
    }

    pub(super) async fn handle_ui_hitbox_click(&mut self, hb: flatland_ui::UiHitBox, x: f32) {
        let id = hb.instance_id.clone();
        self.focused_instance = Some(id.clone());
        let _ = self.places.send_wm(&format!("FOCUS {id}")).await;
        match hb.kind {
            flatland_ui::UiHitKind::Button { action } => {
                let val = self
                    .instances
                    .get(&id)
                    .and_then(|inst| inst.input_drafts.values().next().cloned())
                    .unwrap_or_default();
                let _ = self.dispatch_instance_event(&id, &action, "", &val).await;
            }
            flatland_ui::UiHitKind::Input { field, action } => {
                if let Some(inst) = self.instances.get_mut(&id) {
                    inst.focused_field = Some(field);
                    inst.focused_action = Some(action);
                }
                let _ = self.apply_scene().await;
            }
            flatland_ui::UiHitKind::Toggle { action, next_checked } => {
                let val = if next_checked { "true" } else { "false" };
                let _ = self.dispatch_instance_event(&id, &action, "", val).await;
            }
            flatland_ui::UiHitKind::Slider { action, min, max } => {
                let ratio = ((x - hb.x as f32) / (hb.w.max(1) as f32)).clamp(0.0, 1.0);
                let v = min + ((max - min) as f32 * ratio).round() as u64;
                let _ = self.dispatch_instance_event(&id, &action, "", &v.to_string()).await;
            }
            flatland_ui::UiHitKind::ToggleFloat => {
                let _ = self.places.send_wm(&format!("TOGGLE_FLOAT {id}")).await;
                if let Some(inst) = self.instances.get_mut(&id) {
                    inst.wm_floating = !inst.wm_floating;
                }
                let _ = self.instances.save();
                let _ = self.apply_scene().await;
            }
            flatland_ui::UiHitKind::MoveToFigments => {
                let _ = self.move_instance(&id, instances::RenderTarget::Figments).await;
            }
            flatland_ui::UiHitKind::CloseInstance => {
                let _ = self.close_instance(&id).await;
            }
        }
    }

    pub(super) async fn commit_pointer_op(&mut self, op: wm_input::PointerOp) {
        match op {
            wm_input::PointerOp::Default => {}
            wm_input::PointerOp::MoveFloating {
                win_id,
                orig_w,
                orig_h,
                cur_x,
                cur_y,
                moved,
                ..
            } => {
                if moved {
                    let xs = cur_x.max(0).to_string();
                    let ys = cur_y.max(TOP_BAR_H as i32).to_string();
                    let ws = orig_w.max(200).to_string();
                    let hs = orig_h.max(140).to_string();
                    let _ = self.places.send_wm2(&["FLOAT_SET", &win_id, &xs, &ys, &ws, &hs]).await;
                }
                let _ = self.apply_scene().await;
            }
            wm_input::PointerOp::ResizeFloating {
                win_id,
                cur_x,
                cur_y,
                cur_w,
                cur_h,
                ..
            } => {
                let xs = cur_x.max(0).to_string();
                let ys = cur_y.max(TOP_BAR_H as i32).to_string();
                let ws = cur_w.max(200).to_string();
                let hs = cur_h.max(140).to_string();
                let _ = self.places.send_wm2(&["FLOAT_SET", &win_id, &xs, &ys, &ws, &hs]).await;
                let _ = self.apply_scene().await;
            }
        }
    }
}

pub(super) fn spawn_mouse_listener(mouse_source: fptr::MouseSourceProxy, tx: UnboundedSender<ShellMsg>) {
    fasync::Task::local(async move {
        let mut was_pressed = false;
        let mut transform: [f32; 9] = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        loop {
            match mouse_source.watch().await {
                Ok(events) => {
                    let mut coalesced_move: Option<(f32, f32)> = None;
                    for e in events {
                        if let Some(vp) = e.view_parameters {
                            transform = vp.viewport_to_view_transform;
                        }
                        if let Some(si) = e.stream_info {
                            if si.status == fptr::MouseViewStatus::Exited {
                                if was_pressed {
                                    was_pressed = false;
                                    coalesced_move = None;
                                    let _ = tx.unbounded_send(ShellMsg::MouseExit);
                                }
                            }
                        }
                        if let Some(fptr::MousePointerSample {
                            position_in_viewport: Some([px, py]),
                            pressed_buttons,
                            ..
                        }) = e.pointer_sample
                        {
                            let vx = transform[0] * px + transform[3] * py + transform[6];
                            let vy = transform[1] * px + transform[4] * py + transform[7];
                            let is_pressed =
                                pressed_buttons.as_ref().map(|b| !b.is_empty()).unwrap_or(false);
                            if is_pressed && !was_pressed {
                                coalesced_move = None;
                                let _ = tx.unbounded_send(ShellMsg::MouseClick { x: vx, y: vy });
                            } else if is_pressed && was_pressed {
                                coalesced_move = Some((vx, vy));
                            } else if !is_pressed && was_pressed {
                                coalesced_move = None;
                                let _ = tx.unbounded_send(ShellMsg::MouseUp { x: vx, y: vy });
                            }
                            was_pressed = is_pressed;
                        }
                    }
                    if let Some((mx, my)) = coalesced_move {
                        let _ = tx.unbounded_send(ShellMsg::MouseMove { x: mx, y: my });
                    }
                }
                Err(_) => break,
            }
        }
    })
    .detach();
}

pub(super) fn spawn_keyboard_listener(
    view_ref: fviews::ViewRef,
    tx: UnboundedSender<ShellMsg>,
    input_locked_flag: Arc<AtomicBool>,
) {
    fasync::Task::local(async move {
        let keyboard = match connect_to_protocol::<finput3::KeyboardMarker>() {
            Ok(k) => k,
            Err(e) => {
                warn!("Keyboard protocol unavailable: {e:?}");
                return;
            }
        };
        let (client_end, mut stream) =
            fidl::endpoints::create_request_stream::<finput3::KeyboardListenerMarker>();
        if let Err(e) = keyboard.add_listener(view_ref, client_end).await {
            warn!("Keyboard.add_listener failed: {e:?}");
            return;
        }
        info!("Registered root KeyboardListener for Hirsel-OS global hotkeys, tiling/floating WM, SAS, and vm-dev typing");
        let mut tracker = wm_input::ModifierTracker::default();
        while let Some(Ok(finput3::KeyboardListenerRequest::OnKeyEvent { event, responder })) =
            stream.next().await
        {
            tracker.update(&event);
            let mut handled = finput3::KeyEventStatus::NotHandled;
            let is_pressed = event.type_ == Some(finput3::KeyEventType::Pressed);
            if is_pressed {
                let is_locked = input_locked_flag.load(Ordering::Acquire);
                if let Some(action) =
                    wm_input::classify_global_shortcut(&tracker, &event, false, is_locked)
                {
                    match action {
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
                    }
                    handled = finput3::KeyEventStatus::Handled;
                } else {
                    match event.key {
                        Some(finput::Key::Up) => {
                            let _ = tx.unbounded_send(ShellMsg::KeyUp);
                            handled = finput3::KeyEventStatus::Handled;
                        }
                        Some(finput::Key::Down) => {
                            let _ = tx.unbounded_send(ShellMsg::KeyDown);
                            handled = finput3::KeyEventStatus::Handled;
                        }
                        Some(finput::Key::Enter) | Some(finput::Key::KeypadEnter) => {
                            let _ = tx.unbounded_send(ShellMsg::DevKeyEnter);
                            handled = finput3::KeyEventStatus::Handled;
                        }
                        Some(finput::Key::Escape) => {
                            let _ = tx.unbounded_send(ShellMsg::WmCommand {
                                cmd: "CLOSE_OR_DENY".into(),
                                reply: None,
                            });
                            handled = finput3::KeyEventStatus::Handled;
                        }
                        Some(finput::Key::Backspace) => {
                            let _ = tx.unbounded_send(ShellMsg::DevKeyBackspace);
                            handled = finput3::KeyEventStatus::Handled;
                        }
                        Some(finput::Key::Tab) => {
                            let _ = tx.unbounded_send(ShellMsg::SasCycleHost);
                            handled = finput3::KeyEventStatus::Handled;
                        }
                        _ => {
                            if let Some(finput3::KeyMeaning::Codepoint(cp)) = event.key_meaning {
                                if let Some(ch) = char::from_u32(cp) {
                                    if !ch.is_control() {
                                        let _ = tx.unbounded_send(ShellMsg::DevKeyChar(ch));
                                        handled = finput3::KeyEventStatus::Handled;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            let _ = responder.send(handled);
        }
    })
    .detach();
}


