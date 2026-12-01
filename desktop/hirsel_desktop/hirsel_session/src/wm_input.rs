// Trusted WebEngine `/svc` Allowlist, `fuchsia.ui.input3.Keyboard` Proxy,
// Global WM Shortcut Classifier, and `PointerOp` Drag/Resize State Machine.
//
// Security guarantees:
//   1. WebEngine receives ONLY explicitly allowlisted protocols — NEVER
//      `fuchsia.hirsel.egress.Gateway`, `fuchsia.hirsel.acp.*`, `HypervisorResource`,
//      `power.statecontrol.Admin`, `scene.Manager`, `driver.development.Manager`,
//      `kernel.Stats`, or `web.ContextProvider`.
//   2. `fuchsia.ui.input3.Keyboard` is proxied so global WM shortcuts (`Meta+*`,
//      `F1..F8`, `F11`, `Ctrl+Shift+Arrows`) and `F6` SAS work even while Chromium
//      holds Scenic leaf focus, and a hung Chromium listener can NEVER deadlock
//      `text_manager`'s global lock (`Cancel`/`Sync` acked immediately; 150ms key deadline).

use anyhow::{Context, Result};
use fidl::endpoints::{ClientEnd, create_endpoints, create_request_stream};
use fidl_fuchsia_input as finput;
use fidl_fuchsia_io as fio;
use fidl_fuchsia_ui_input3 as finput3;
use fuchsia_async as fasync;
use fuchsia_component::client::connect_to_protocol;
use fuchsia_component::server::ServiceFs;
use futures::{FutureExt, StreamExt};
use log::warn;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Exact protocol allowlist exposed to Chromium WebEngine contexts.
const WEBENGINE_SVC_ALLOWLIST: &[&str] = &[
    "fuchsia.accessibility.semantics.SemanticsManager",
    "fuchsia.buildinfo.Provider",
    "fuchsia.device.NameProvider",
    "fuchsia.fonts.Provider",
    "fuchsia.hwinfo.Product",
    "fuchsia.intl.PropertyProvider",
    "fuchsia.kernel.VmexResource",
    "fuchsia.logger.LogSink",
    "fuchsia.media.Audio",
    "fuchsia.media.AudioDeviceEnumerator",
    "fuchsia.media.ProfileProvider",
    "fuchsia.memorypressure.Provider",
    "fuchsia.net.interfaces.State",
    "fuchsia.net.name.Lookup",
    "fuchsia.posix.socket.Provider",
    "fuchsia.process.Launcher",
    "fuchsia.scheduler.RoleManager",
    "fuchsia.sysmem.Allocator",
    "fuchsia.sysmem2.Allocator",
    "fuchsia.tracing.perfetto.ProducerConnector",
    "fuchsia.tracing.provider.Registry",
    "fuchsia.ui.composition.Allocator",
    "fuchsia.ui.composition.Flatland",
    "fuchsia.ui.display.singleton.Info",
    "fuchsia.vulkan.loader.Loader",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GlobalKeyAction {
    WmCmd(String),
    ToggleActivity,
    StageDemoEffect,
}

/// Tracks modifier state cleanly across `Pressed`, `Released`, `Sync`, and `Cancel`
/// so focus transitions never leave stuck Alt/Ctrl/Shift/Meta keys.
#[derive(Default, Clone, Debug)]
pub struct ModifierTracker {
    pub alt: bool,
    pub ctrl: bool,
    pub shift: bool,
    pub meta: bool,
    pub consumed_keys: HashSet<finput::Key>,
}

impl ModifierTracker {
    pub fn update(&mut self, event: &finput3::KeyEvent) {
        let etype = event.type_;
        let set_val = match etype {
            Some(finput3::KeyEventType::Pressed) | Some(finput3::KeyEventType::Sync) => Some(true),
            Some(finput3::KeyEventType::Released) | Some(finput3::KeyEventType::Cancel) => {
                Some(false)
            }
            None => None,
        };
        if let Some(down) = set_val {
            if let Some(k) = event.key {
                match k {
                    finput::Key::LeftAlt | finput::Key::RightAlt => self.alt = down,
                    finput::Key::LeftCtrl | finput::Key::RightCtrl => self.ctrl = down,
                    finput::Key::LeftShift | finput::Key::RightShift => self.shift = down,
                    finput::Key::LeftMeta | finput::Key::RightMeta => self.meta = down,
                    _ => {}
                }
            }
        }
        if matches!(etype, Some(finput3::KeyEventType::Cancel)) {
            self.consumed_keys.clear();
        }
    }

    pub fn effective_mods(&self, event: &finput3::KeyEvent) -> (bool, bool, bool, bool) {
        let mods = event.modifiers.unwrap_or(finput3::Modifiers::empty());
        let alt = self.alt
            || mods.intersects(
                finput3::Modifiers::ALT
                    | finput3::Modifiers::LEFT_ALT
                    | finput3::Modifiers::RIGHT_ALT,
            );
        let ctrl = self.ctrl
            || mods.intersects(
                finput3::Modifiers::CTRL
                    | finput3::Modifiers::LEFT_CTRL
                    | finput3::Modifiers::RIGHT_CTRL,
            );
        let shift = self.shift
            || mods.intersects(
                finput3::Modifiers::SHIFT
                    | finput3::Modifiers::LEFT_SHIFT
                    | finput3::Modifiers::RIGHT_SHIFT,
            );
        let meta = self.meta
            || mods.intersects(
                finput3::Modifiers::META
                    | finput3::Modifiers::LEFT_META
                    | finput3::Modifiers::RIGHT_META,
            );
        (alt, ctrl, shift, meta)
    }
}

/// Classify global WM shortcuts.
/// - `from_chromium = true`: reserves `Meta+*`, `F1..F8`, `F11`, and `Ctrl+Shift+Arrows/0`
///   globally while leaving plain `Alt+*` available to web apps/editors inside Chromium.
/// - `from_chromium = false` (root view): also honors legacy `Alt+Arrows/HJKL/[]/0` split keys.
pub fn classify_global_shortcut(
    tracker: &ModifierTracker,
    event: &finput3::KeyEvent,
    from_chromium: bool,
    locked: bool,
) -> Option<GlobalKeyAction> {
    if event.type_ != Some(finput3::KeyEventType::Pressed) {
        return None;
    }
    let key = event.key?;
    let (alt, ctrl, shift, meta) = tracker.effective_mods(event);

    // While SAS or Approval Ceremony is active, ONLY F6 (ToggleSas) and Esc (CloseSas/Deny)
    // are allowed as global shortcuts — all layout/workspace/spawn keys are blocked.
    if locked {
        return match key {
            finput::Key::F6 => Some(GlobalKeyAction::WmCmd("TOGGLE_SAS".into())),
            finput::Key::Escape => Some(GlobalKeyAction::WmCmd("CLOSE_OR_DENY".into())),
            _ => None,
        };
    }

    // 1. Meta (Super/Cmd) tiling + floating + workspace bindings (work everywhere, including inside Chromium!)
    if meta {
        if ctrl {
            return match key {
                finput::Key::H | finput::Key::Left => {
                    Some(GlobalKeyAction::WmCmd("MOVE_COL left".into()))
                }
                finput::Key::L | finput::Key::Right => {
                    Some(GlobalKeyAction::WmCmd("MOVE_COL right".into()))
                }
                _ => None,
            };
        }
        if shift {
            return match key {
                finput::Key::H | finput::Key::Left => {
                    Some(GlobalKeyAction::WmCmd("SWAP_DIR left".into()))
                }
                finput::Key::L | finput::Key::Right => {
                    Some(GlobalKeyAction::WmCmd("SWAP_DIR right".into()))
                }
                finput::Key::K | finput::Key::Up => {
                    Some(GlobalKeyAction::WmCmd("SWAP_DIR up".into()))
                }
                finput::Key::J | finput::Key::Down => {
                    Some(GlobalKeyAction::WmCmd("SWAP_DIR down".into()))
                }
                finput::Key::Space => Some(GlobalKeyAction::WmCmd("TOGGLE_FLOAT".into())),
                finput::Key::Key1 => Some(GlobalKeyAction::WmCmd("WS_MOVE 1".into())),
                finput::Key::Key2 => Some(GlobalKeyAction::WmCmd("WS_MOVE 2".into())),
                finput::Key::Key3 => Some(GlobalKeyAction::WmCmd("WS_MOVE 3".into())),
                finput::Key::Key4 => Some(GlobalKeyAction::WmCmd("WS_MOVE 4".into())),
                finput::Key::Minus => Some(GlobalKeyAction::WmCmd("SCRATCHPAD_SEND".into())),
                finput::Key::Tab => Some(GlobalKeyAction::WmCmd("TAB_PREV".into())),
                _ => None,
            };
        }
        return match key {
            finput::Key::H | finput::Key::Left => {
                Some(GlobalKeyAction::WmCmd("FOCUS_DIR left".into()))
            }
            finput::Key::L | finput::Key::Right => {
                Some(GlobalKeyAction::WmCmd("FOCUS_DIR right".into()))
            }
            finput::Key::K | finput::Key::Up => {
                Some(GlobalKeyAction::WmCmd("FOCUS_DIR up".into()))
            }
            finput::Key::J | finput::Key::Down => {
                Some(GlobalKeyAction::WmCmd("FOCUS_DIR down".into()))
            }
            finput::Key::LeftBrace => Some(GlobalKeyAction::WmCmd("MOVE_COL left".into())),
            finput::Key::RightBrace => Some(GlobalKeyAction::WmCmd("MOVE_COL right".into())),
            finput::Key::Enter => Some(GlobalKeyAction::WmCmd("SWAP_MASTER".into())),
            finput::Key::T => Some(GlobalKeyAction::WmCmd("TOGGLE_COL_TABBED".into())),
            finput::Key::Tab => Some(GlobalKeyAction::WmCmd("TAB_NEXT".into())),
            finput::Key::Space => Some(GlobalKeyAction::WmCmd("FOCUS_LAYER_TOGGLE".into())),
            finput::Key::F => Some(GlobalKeyAction::WmCmd("TOGGLE_FULLSCREEN".into())),
            finput::Key::M => Some(GlobalKeyAction::WmCmd("LAYOUT_PRESET monocle".into())),
            finput::Key::Key0 => Some(GlobalKeyAction::WmCmd("SPLIT_RESET".into())),
            finput::Key::Key1 => Some(GlobalKeyAction::WmCmd("WS_SWITCH 1".into())),
            finput::Key::Key2 => Some(GlobalKeyAction::WmCmd("WS_SWITCH 2".into())),
            finput::Key::Key3 => Some(GlobalKeyAction::WmCmd("WS_SWITCH 3".into())),
            finput::Key::Key4 => Some(GlobalKeyAction::WmCmd("WS_SWITCH 4".into())),
            finput::Key::Minus => Some(GlobalKeyAction::WmCmd("SCRATCHPAD_TOGGLE".into())),
            _ => None,
        };
    }

    // 2. Split resize shortcuts: Ctrl+Shift+Arrows/0 globally; Alt+Arrows/HJKL/[]/0 on root view
    if (ctrl && shift) || (!from_chromium && alt && !ctrl) {
        let cmd = match key {
            finput::Key::Left | finput::Key::LeftBrace => Some("SPLIT_X_LEFT"),
            finput::Key::Right | finput::Key::RightBrace => Some("SPLIT_X_RIGHT"),
            finput::Key::Up => Some("SPLIT_Y_UP"),
            finput::Key::Down => Some("SPLIT_Y_DOWN"),
            finput::Key::H if !from_chromium && alt && !ctrl => Some("SPLIT_X_LEFT"),
            finput::Key::L if !from_chromium && alt && !ctrl => Some("SPLIT_X_RIGHT"),
            finput::Key::K if !from_chromium && alt && !ctrl => Some("SPLIT_Y_UP"),
            finput::Key::J if !from_chromium && alt && !ctrl => Some("SPLIT_Y_DOWN"),
            finput::Key::Key0 => Some("SPLIT_RESET"),
            _ => None,
        };
        if let Some(c) = cmd {
            return Some(GlobalKeyAction::WmCmd(c.into()));
        }
    }

    // 3. Global function keys (work even when Chromium Figments or Web #2 has focus!)
    match key {
        finput::Key::F1 => Some(GlobalKeyAction::WmCmd("FOCUS figments".into())),
        finput::Key::F2 => Some(GlobalKeyAction::WmCmd("TOGGLE_DEV".into())),
        finput::Key::F3 => Some(GlobalKeyAction::WmCmd("TOGGLE_WEB".into())),
        finput::Key::F4 => Some(GlobalKeyAction::WmCmd("TOGGLE_ROOM".into())),
        finput::Key::F5 => Some(GlobalKeyAction::StageDemoEffect),
        finput::Key::F6 => Some(GlobalKeyAction::WmCmd("TOGGLE_SAS".into())),
        finput::Key::F7 => Some(GlobalKeyAction::ToggleActivity),
        finput::Key::F8 => Some(GlobalKeyAction::WmCmd("REVOKE".into())),
        finput::Key::F11 => Some(GlobalKeyAction::WmCmd("TOGGLE_FULLSCREEN".into())),
        _ => None,
    }
}

enum WebSvcEvent {
    Keyboard(finput3::KeyboardRequestStream),
    Forward(&'static str, zx::Channel),
}

/// Build an explicitly allowlisted `/svc` directory for a Chromium WebEngine `Context`,
/// intercepting `fuchsia.ui.input3.Keyboard` so `hirsel_shell` handles global WM & SAS
/// shortcuts before Chromium sees them and never exposes private Hirsel protocols.
pub fn spawn_allowlisted_web_svc_dir<F>(
    locked_flag: Arc<AtomicBool>,
    on_global_key: F,
) -> Result<ClientEnd<fio::DirectoryMarker>>
where
    F: Fn(GlobalKeyAction) + Send + Sync + 'static,
{
    let (client_end, server_end) = create_endpoints::<fio::DirectoryMarker>();
    let mut fs = ServiceFs::new_local();

    for &proto in WEBENGINE_SVC_ALLOWLIST {
        fs.add_service_at(proto, move |chan: zx::Channel| {
            Some(WebSvcEvent::Forward(proto, chan))
        });
    }
    fs.add_fidl_service(WebSvcEvent::Keyboard);
    fs.serve_connection(server_end).context("serve allowlisted WebEngine /svc")?;

    let cb = Arc::new(on_global_key);
    fasync::Task::local(async move {
        fs.for_each_concurrent(None, move |ev| {
            let locked = Arc::clone(&locked_flag);
            let cb = Arc::clone(&cb);
            async move {
                match ev {
                    WebSvcEvent::Forward(proto, chan) => {
                        let path = format!("/svc/{proto}");
                        if let Err(e) = fdio::service_connect(&path, chan) {
                            warn!("WebEngine allowlist forward `{proto}` failed: {e:?}");
                        }
                    }
                    WebSvcEvent::Keyboard(stream) => {
                        serve_keyboard_proxy(stream, locked, cb).await;
                    }
                }
            }
        })
        .await;
    })
    .detach();

    Ok(client_end)
}

async fn serve_keyboard_proxy<F>(
    mut stream: finput3::KeyboardRequestStream,
    locked_flag: Arc<AtomicBool>,
    on_global_key: Arc<F>,
) where
    F: Fn(GlobalKeyAction) + Send + Sync + 'static,
{
    // Dedicated upstream connection per WebEngine Keyboard client so connection lifetimes match.
    let upstream = match connect_to_protocol::<finput3::KeyboardMarker>() {
        Ok(k) => k,
        Err(e) => {
            warn!("Keyboard proxy failed to connect upstream: {e:?}");
            return;
        }
    };

    while let Some(Ok(req)) = stream.next().await {
        match req {
            finput3::KeyboardRequest::AddListener { view_ref, listener, responder } => {
                let child_listener = listener.into_proxy();
                let (proxy_client, mut proxy_stream) =
                    create_request_stream::<finput3::KeyboardListenerMarker>();
                let res = upstream.add_listener(view_ref, proxy_client).await;
                let _ = responder.send();
                if let Err(e) = res {
                    warn!("Keyboard proxy upstream add_listener failed: {e:?}");
                    continue;
                }
                let locked = Arc::clone(&locked_flag);
                let cb = Arc::clone(&on_global_key);
                fasync::Task::local(async move {
                    let mut tracker = ModifierTracker::default();
                    while let Some(Ok(finput3::KeyboardListenerRequest::OnKeyEvent {
                        event,
                        responder,
                    })) = proxy_stream.next().await
                    {
                        tracker.update(&event);
                        let is_sync_or_cancel = matches!(
                            event.type_,
                            Some(finput3::KeyEventType::Sync) | Some(finput3::KeyEventType::Cancel)
                        );
                        if is_sync_or_cancel {
                            // Ack upstream immediately so a hung Chromium listener can NEVER
                            // deadlock text_manager's global lock (keyboard3.rs:128-198).
                            let _ = responder.send(finput3::KeyEventStatus::NotHandled);
                            let child = child_listener.clone();
                            fasync::Task::local(async move {
                                let _ = child.on_key_event(&event).await;
                            })
                            .detach();
                            continue;
                        }

                        let is_locked = locked.load(Ordering::Acquire);

                        // Consume release/repeat of any key whose Press was intercepted globally
                        if let Some(k) = event.key {
                            if event.type_ == Some(finput3::KeyEventType::Released)
                                && tracker.consumed_keys.remove(&k)
                            {
                                let _ = responder.send(finput3::KeyEventStatus::Handled);
                                continue;
                            }
                            if event.type_ == Some(finput3::KeyEventType::Pressed)
                                && event.repeat_sequence.unwrap_or(0) > 0
                                && tracker.consumed_keys.contains(&k)
                            {
                                let _ = responder.send(finput3::KeyEventStatus::Handled);
                                continue;
                            }
                        }

                        if let Some(action) =
                            classify_global_shortcut(&tracker, &event, true, is_locked)
                        {
                            if let Some(k) = event.key {
                                tracker.consumed_keys.insert(k);
                            }
                            cb(action);
                            let _ = responder.send(finput3::KeyEventStatus::Handled);
                            continue;
                        }

                        // While locked, never deliver ANY key event to Chromium!
                        if is_locked {
                            let _ = responder.send(finput3::KeyEventStatus::Handled);
                            continue;
                        }

                        // Forward to Chromium with a 150ms deadline (far below text_manager's 2s lock timeout)
                        let fwd = child_listener.on_key_event(&event).fuse();
                        let deadline = fasync::Timer::new(Duration::from_millis(150)).fuse();
                        futures::pin_mut!(fwd, deadline);
                        let status = futures::select! {
                            r = fwd => r.unwrap_or(finput3::KeyEventStatus::NotHandled),
                            _ = deadline => finput3::KeyEventStatus::NotHandled,
                        };
                        let _ = responder.send(status);
                    }
                })
                .detach();
            }
        }
    }
}

// ── Interactive Pointer Grab State Machine (`PointerOp`) ──────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResizeEdges {
    pub left: bool,
    pub right: bool,
    pub top: bool,
    pub bottom: bool,
}

impl ResizeEdges {
    pub fn any(self) -> bool {
        self.left || self.right || self.top || self.bottom
    }
}

/// Outer resize-border grab thickness (px outside floating window edges so we never cover scrollbars).
pub const RESIZE_STRIP_OUTER_PX: f32 = 8.0;
pub const RESIZE_STRIP_CORNER_PX: f32 = 22.0;

/// Detect whether pointer `(x, y)` lies on the outer resize strip around floating window `(rx, ry, rw, rh)`.
pub fn hit_floating_resize_edges(
    x: f32,
    y: f32,
    rx: f32,
    ry: f32,
    rw: f32,
    rh: f32,
) -> ResizeEdges {
    let g = RESIZE_STRIP_OUTER_PX;
    let in_outer = x >= rx - g && x <= rx + rw + g && y >= ry - g && y <= ry + rh + g;
    let in_inner = x >= rx + 2.0 && x <= rx + rw - 2.0 && y >= ry + 2.0 && y <= ry + rh - 2.0;
    if !in_outer || in_inner {
        return ResizeEdges { left: false, right: false, top: false, bottom: false };
    }
    let left = x < rx + RESIZE_STRIP_CORNER_PX && (x < rx + 2.0 || y < ry + 2.0 || y > ry + rh - 2.0);
    let right = x > rx + rw - RESIZE_STRIP_CORNER_PX
        && (x > rx + rw - 2.0 || y < ry + 2.0 || y > ry + rh - 2.0);
    let top = y < ry + RESIZE_STRIP_CORNER_PX && (y < ry + 2.0 || x < rx + 2.0 || x > rx + rw - 2.0);
    let bottom = y > ry + rh - RESIZE_STRIP_CORNER_PX
        && (y > ry + rh - 2.0 || x < rx + 2.0 || x > rx + rw - 2.0);
    ResizeEdges { left, right, top, bottom }
}

#[derive(Clone, Debug)]
pub enum PointerOp {
    Default,
    MoveFloating {
        win_id: String,
        start_x: f32,
        start_y: f32,
        orig_x: i32,
        orig_y: i32,
        orig_w: u32,
        orig_h: u32,
        cur_x: i32,
        cur_y: i32,
        moved: bool,
    },
    ResizeFloating {
        win_id: String,
        edges: ResizeEdges,
        start_x: f32,
        start_y: f32,
        orig_x: i32,
        orig_y: i32,
        orig_w: i32,
        orig_h: i32,
        cur_x: i32,
        cur_y: i32,
        cur_w: i32,
        cur_h: i32,
    },
}

impl PointerOp {
    pub fn is_active(&self) -> bool {
        !matches!(self, PointerOp::Default)
    }

    pub fn target_win_id(&self) -> Option<&str> {
        match self {
            PointerOp::Default => None,
            PointerOp::MoveFloating { win_id, .. } | PointerOp::ResizeFloating { win_id, .. } => {
                Some(win_id.as_str())
            }
        }
    }

    /// Compute updated floating outline rect during drag-resize (anchored to opposite edge, zero drift).
    pub fn update_motion(&mut self, x: f32, y: f32, top_bar_h: i32, screen_w: i32, screen_h: i32) {
        match self {
            PointerOp::Default => {}
            PointerOp::MoveFloating {
                start_x,
                start_y,
                orig_x,
                orig_y,
                orig_w,
                orig_h,
                cur_x,
                cur_y,
                moved,
                ..
            } => {
                let dx = x - *start_x;
                let dy = y - *start_y;
                if dx * dx + dy * dy >= 16.0 {
                    *moved = true;
                }
                let max_x = (screen_w - (*orig_w as i32).min(48)).max(0);
                let max_y = (screen_h - (*orig_h as i32).min(48)).max(top_bar_h);
                *cur_x = (*orig_x + dx.round() as i32).clamp(0, max_x);
                *cur_y = (*orig_y + dy.round() as i32).clamp(top_bar_h, max_y);
            }
            PointerOp::ResizeFloating {
                edges,
                start_x,
                start_y,
                orig_x,
                orig_y,
                orig_w,
                orig_h,
                cur_x,
                cur_y,
                cur_w,
                cur_h,
                ..
            } => {
                let dx = (x - *start_x).round() as i32;
                let dy = (y - *start_y).round() as i32;
                let min_w = 200i32;
                let min_h = 140i32;
                let max_w = (screen_w - 20).max(min_w);
                let max_h = (screen_h - top_bar_h - 20).max(min_h);

                let mut nx = *orig_x;
                let mut ny = *orig_y;
                let mut nw = *orig_w;
                let mut nh = *orig_h;

                if edges.right {
                    nw = (*orig_w + dx).clamp(min_w, max_w.min(screen_w - *orig_x));
                }
                if edges.left {
                    let right_anchor = *orig_x + *orig_w;
                    nw = (*orig_w - dx).clamp(min_w, max_w.min(right_anchor));
                    nx = (right_anchor - nw).max(0);
                }
                if edges.bottom {
                    nh = (*orig_h + dy).clamp(min_h, max_h.min(screen_h - *orig_y));
                }
                if edges.top {
                    let bottom_anchor = *orig_y + *orig_h;
                    let max_top_h = (bottom_anchor - top_bar_h).max(min_h);
                    nh = (*orig_h - dy).clamp(min_h, max_h.min(max_top_h));
                    ny = (bottom_anchor - nh).max(top_bar_h);
                }
                *cur_x = nx;
                *cur_y = ny;
                *cur_w = nw;
                *cur_h = nh;
            }
        }
    }
}
