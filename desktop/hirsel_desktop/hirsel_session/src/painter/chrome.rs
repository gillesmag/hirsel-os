use super::{Canvas, palette_for};
use crate::places_client::{ScenePlan, TabBarJson};
use crate::script::{TOP_BAR_LEFT_ISLAND_W, top_bar_left_pills};
use crate::ui_fonts::{FONT_MONO, FONT_UI};

pub(super) fn fmt_dollars(micros: u64) -> String {
    let cents = micros / 10_000;
    format!("${}.{:02}", cents / 100, cents % 100)
}

/// Workspace switcher island geometry in Top Bar (Workspaces 1..4).
/// Placed immediately right of the left domain island (`10 + 434 = 444`) so existing
/// pill hitboxes (`92..438`) remain unchanged.
pub const WS_ISLAND_X: usize = 452;
pub const WS_PILL_W: usize = 26;
pub const WS_PILL_GAP: usize = 3;
pub const WS_COUNT_UI: usize = 4;
pub const WS_ISLAND_W: usize = 8 + WS_COUNT_UI * WS_PILL_W + (WS_COUNT_UI - 1) * WS_PILL_GAP + 8;

/// Returns 1-based workspace number (`1..=4`) if `(x, y)` hits a workspace switcher pill.
pub fn top_bar_ws_hit(x: f32, y: f32) -> Option<u64> {
    if y < 8.0 || y >= 36.0 {
        return None;
    }
    let rx = x - (WS_ISLAND_X as f32 + 6.0);
    if rx < 0.0 {
        return None;
    }
    let stride = (WS_PILL_W + WS_PILL_GAP) as f32;
    let idx = (rx / stride).floor() as usize;
    let within = rx - (idx as f32) * stride;
    if idx < WS_COUNT_UI && within <= WS_PILL_W as f32 {
        Some((idx + 1) as u64)
    } else {
        None
    }
}

/// Paint a compositor-owned column tab strip (`TAB_BAR_H = 26px`) for derived/manual tabbed columns.
pub fn paint_tab_bar(c: &mut Canvas<'_>, bar: &TabBarJson, theme: &str) {
    let pal = palette_for(theme);
    let w = c.width;
    let h = c.height;
    c.fill_rect(0, 0, w, h, pal.ground);
    c.fill_rounded_rect(0, 0, w, h, 8.0, pal.raised);
    c.stroke_rounded_rect(0, 0, w, h, 8.0, 1.0, pal.line_strong);

    let count = bar.tabs.len();
    if count == 0 {
        return;
    }
    let pad = 4usize;
    let gap = 4usize;
    let avail = w.saturating_sub(pad * 2 + gap * count.saturating_sub(1));
    let tab_w = (avail / count).max(24);
    let mut tx = pad;
    for (idx, tab) in bar.tabs.iter().enumerate() {
        let tw = if idx + 1 == count {
            w.saturating_sub(tx + pad)
        } else {
            tab_w
        };
        let (bg, border, fg) = if tab.focused {
            (pal.cobalt_tint, pal.cobalt, pal.ink)
        } else if tab.active {
            (pal.paper, pal.line_strong, pal.ink)
        } else {
            (pal.sunk, pal.line, pal.ink3)
        };
        c.fill_rounded_rect(tx, 3, tw, h.saturating_sub(6), 6.0, bg);
        c.stroke_rounded_rect(tx, 3, tw, h.saturating_sub(6), 6.0, 1.0, border);
        let label = match tab.id.as_str() {
            "figments" => "Figments",
            "vm_dev" => "Shell",
            "activity" => "Activity",
            "web_untrusted" => "Web",
            other => other,
        };
        c.draw_text_center(&FONT_MONO, tx, 3, tw, h.saturating_sub(6), label, fg);
        tx += tw + gap;
    }
}

/// Given local `(rx, ry)` inside a tab bar of width `w` with `count` tabs, returns clicked tab index.
pub fn tab_bar_hit_index(rx: f32, w: u64, count: usize) -> Option<usize> {
    if count == 0 || rx < 0.0 || rx >= w as f32 {
        return None;
    }
    let idx = ((rx / (w.max(1) as f32)) * (count as f32)).floor() as usize;
    Some(idx.min(count - 1))
}
/// Floating 3-island Top Bar (Waybar / Quickshell × Figments "One Sun") in real Host Grotesk + Fragment Mono.
/// Pill hitboxes come directly from `crate::script::top_bar_left_pills()` so painting, mouse clicks,
/// and the OS visual tree (`GET /_hirsel/tree`) share a single source of truth.
pub fn paint_top_bar(
    c: &mut Canvas<'_>,
    plan: &ScenePlan,
    theme: &str,
    powerbox_toast: &str,
    sys_menu_open: bool,
) {
    let pal = palette_for(theme);
    let locked = plan.sas || plan.outbox.status == "staged";

    c.fill_rect(0, 0, c.width, c.height, pal.ground);

    let bar_y = 8usize;
    let bar_h = 28usize;
    let rad = 14.0f32;
    let cy_f = (bar_y + bar_h / 2) as f32;

    // ── LEFT ISLAND: Brand (macOS-style System Menu trigger) + Workspace / Domain pills ──
    let left_x = 10usize;
    let left_w = TOP_BAR_LEFT_ISLAND_W;
    c.fill_rounded_rect(left_x, bar_y, left_w, bar_h, rad, pal.paper);
    c.stroke_rounded_rect(left_x, bar_y, left_w, bar_h, rad, 1.0, pal.line_strong);

    if sys_menu_open {
        c.fill_rounded_rect(left_x + 3, bar_y + 3, 69, bar_h - 6, 11.0, pal.cobalt_tint);
    }
    let brand_dot = if locked { pal.vermilion } else { pal.cobalt };
    c.fill_circle((left_x + 16) as f32, cy_f, 3.8, brand_dot);
    c.draw_text_cy(&FONT_UI, (left_x + 26) as i32, bar_y, bar_h, 88, "hirsel", pal.ink);
    c.fill_rect(left_x + 74, bar_y + 7, 1, bar_h - 14, pal.line_strong);

    for p in top_bar_left_pills() {
        let px = p.x as usize;
        let pw = p.w as usize;
        let (active, tint, accent) = match p.id {
            "pill-figments" => (plan.focused == "figments" && !locked, pal.cobalt_tint, pal.cobalt),
            "pill-shell" => (plan.layout.vm_dev.is_some(), pal.sap_tint, pal.sap),
            "pill-activity" => (plan.layout.activity.is_some(), pal.cobalt_tint, pal.cobalt),
            _ => (plan.layout.web.is_some(), pal.ochre_tint, pal.ochre),
        };
        if active {
            c.fill_rounded_rect(px, bar_y + 3, pw, bar_h - 6, 11.0, tint);
            c.fill_circle((px + 10) as f32, cy_f, 3.0, accent);
            c.draw_text_cy(&FONT_UI, (px + 19) as i32, bar_y, bar_h, (px + pw - 4) as i32, p.label, pal.ink);
        } else {
            c.fill_circle((px + 10) as f32, cy_f, 2.4, pal.line_strong);
            c.draw_text_cy(&FONT_UI, (px + 19) as i32, bar_y, bar_h, (px + pw - 4) as i32, p.label, pal.ink2);
        }
    }

    // ── WORKSPACE SWITCHER ISLAND (Workspaces 1..4) ──
    if c.width > WS_ISLAND_X + WS_ISLAND_W + 220 {
        c.fill_rounded_rect(WS_ISLAND_X, bar_y, WS_ISLAND_W, bar_h, rad, pal.paper);
        c.stroke_rounded_rect(WS_ISLAND_X, bar_y, WS_ISLAND_W, bar_h, rad, 1.0, pal.line_strong);
        for wi in 0..WS_COUNT_UI {
            let num = (wi + 1) as u64;
            let px = WS_ISLAND_X + 6 + wi * (WS_PILL_W + WS_PILL_GAP);
            let is_active = plan.active_ws == num;
            let has_wins = plan
                .workspaces
                .iter()
                .find(|w| w.id == num)
                .map(|w| w.window_count > 0)
                .unwrap_or(num == 1);
            let lbl = format!("{num}");
            if is_active {
                c.fill_rounded_rect(px, bar_y + 4, WS_PILL_W, bar_h - 8, 9.0, pal.cobalt_tint);
                c.stroke_rounded_rect(px, bar_y + 4, WS_PILL_W, bar_h - 8, 9.0, 1.0, pal.cobalt);
                c.draw_text_center(&FONT_MONO, px, bar_y + 4, WS_PILL_W, bar_h - 8, &lbl, pal.ink);
            } else {
                let fg = if has_wins { pal.ink2 } else { pal.ink3 };
                c.draw_text_center(&FONT_MONO, px, bar_y + 4, WS_PILL_W, bar_h - 8, &lbl, fg);
                if has_wins {
                    c.fill_circle((px + WS_PILL_W / 2) as f32, (bar_y + bar_h - 4) as f32, 1.6, pal.sap);
                }
            }
        }
    }

    // ── CENTER DYNAMIC ISLAND: Room · Focus · Workspace/Mode, Powerbox Toast, or Trusted Chrome Lock ──
    let (mid_txt, mid_bg, mid_border, mid_dot, mid_fg) = if locked {
        (
            "Trusted Chrome · Capture Locked".to_string(),
            pal.vermilion_tint,
            pal.vermilion,
            pal.vermilion,
            pal.ink,
        )
    } else if !powerbox_toast.is_empty() {
        (
            format!("Powerbox · {powerbox_toast}"),
            pal.sap_tint,
            pal.sap,
            pal.sap,
            pal.ink,
        )
    } else {
        let focus_lbl = match plan.focused.as_str() {
            "figments" => "Figments",
            "vm_dev" => "Shell",
            "activity" => "Activity",
            "web_untrusted" => "Web #2",
            "" => "Empty",
            other => other,
        };
        let ws_name = plan
            .workspaces
            .iter()
            .find(|w| w.id == plan.active_ws)
            .map(|w| w.name.as_str())
            .unwrap_or("Studio");
        let mode_suffix = if plan.fullscreen.is_some() {
            " · Full"
        } else if plan.scratchpad_visible.is_some() {
            " · Scratch"
        } else if plan.windows.iter().any(|w| w.visible && w.focused && w.placement == "floating") {
            " · Float"
        } else {
            ""
        };
        (
            format!("{} · {} · {}{}", pal.label, ws_name, focus_lbl, mode_suffix),
            pal.paper,
            pal.line_strong,
            pal.cobalt,
            pal.ink2,
        )
    };
    let mid_tw = FONT_UI.measure_width(&mid_txt) as usize;
    let mid_w = (mid_tw + 38).min(380);
    let mid_x = (c.width.saturating_sub(mid_w)) / 2;
    let left_end = if c.width > WS_ISLAND_X + WS_ISLAND_W + 220 {
        WS_ISLAND_X + WS_ISLAND_W
    } else {
        left_x + left_w
    };
    if mid_x > left_end + 10 {
        c.fill_rounded_rect(mid_x, bar_y, mid_w, bar_h, rad, mid_bg);
        c.stroke_rounded_rect(mid_x, bar_y, mid_w, bar_h, rad, 1.0, mid_border);
        c.fill_circle((mid_x + 14) as f32, cy_f, 3.2, mid_dot);
        c.draw_text_cy(
            &FONT_UI,
            (mid_x + 24) as i32,
            bar_y,
            bar_h,
            (mid_x + mid_w - 10) as i32,
            &mid_txt,
            mid_fg,
        );
    }

    // ── RIGHT ISLAND: Bank Budget · Egress Caretaker · Capture · Settings Trigger ──
    let bank_txt = format!(
        "{}/{}",
        fmt_dollars(plan.bank_spent_micros),
        fmt_dollars(plan.bank_limit_micros)
    );
    let conn_txt = if plan.agent_conn { "egress" } else { "revoked" };
    let conn_dot = if plan.agent_conn { pal.sap } else { pal.vermilion };
    let cap_txt = if plan.capture_allowed { "sys" } else { "locked" };
    let cap_col = if plan.capture_allowed { pal.ink2 } else { pal.vermilion };

    let bank_w = FONT_MONO.measure_width(&bank_txt) as usize;
    let conn_w = FONT_UI.measure_width(conn_txt) as usize;
    let cap_w = FONT_UI.measure_width(cap_txt) as usize;
    let right_w = 14 + bank_w + 10 + 1 + 10 + 11 + conn_w + 10 + 1 + 10 + cap_w + 14;
    let right_x = c.width.saturating_sub(right_w + 10);

    c.fill_rounded_rect(right_x, bar_y, right_w, bar_h, rad, pal.paper);
    c.stroke_rounded_rect(right_x, bar_y, right_w, bar_h, rad, 1.0, pal.line_strong);

    let mut rx = (right_x + 14) as i32;
    let rmax = (right_x + right_w - 8) as i32;
    rx = c.draw_text_cy(&FONT_MONO, rx, bar_y, bar_h, rmax, &bank_txt, pal.ink2) + 10;
    c.fill_rect(rx as usize, bar_y + 7, 1, bar_h - 14, pal.line_strong);
    rx += 11;

    c.fill_circle((rx + 3) as f32, cy_f, 3.2, conn_dot);
    rx += 11;
    rx = c.draw_text_cy(
        &FONT_UI,
        rx,
        bar_y,
        bar_h,
        rmax,
        conn_txt,
        if plan.agent_conn { pal.ink } else { pal.vermilion },
    ) + 10;
    c.fill_rect(rx as usize, bar_y + 7, 1, bar_h - 14, pal.line_strong);
    rx += 11;

    c.draw_text_cy(&FONT_UI, rx, bar_y, bar_h, rmax, cap_txt, cap_col);
}

pub const SYS_MENU_X: i32 = 10;
pub const SYS_MENU_Y: i32 = 42;
pub const SYS_MENU_W: u32 = 224;
pub const SYS_MENU_H: u32 = 204;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SysMenuAction {
    Settings,
    Activity,
    Shell,
    Restart,
    Shutdown,
}

struct SysMenuRow {
    y: usize,
    h: usize,
    label: &'static str,
    shortcut: &'static str,
    action: SysMenuAction,
}

const SYS_MENU_ROWS: [SysMenuRow; 5] = [
    SysMenuRow { y: 34, h: 28, label: "System Settings...", shortcut: "", action: SysMenuAction::Settings },
    SysMenuRow { y: 64, h: 28, label: "Activity Manager", shortcut: "F7", action: SysMenuAction::Activity },
    SysMenuRow { y: 94, h: 28, label: "System Shell", shortcut: "F2", action: SysMenuAction::Shell },
    SysMenuRow { y: 134, h: 30, label: "Restart...", shortcut: "", action: SysMenuAction::Restart },
    SysMenuRow { y: 166, h: 30, label: "Shut Down...", shortcut: "", action: SysMenuAction::Shutdown },
];

pub fn system_menu_hit(x: f32, y: f32) -> Option<SysMenuAction> {
    let rx = x - SYS_MENU_X as f32;
    let ry = y - SYS_MENU_Y as f32;
    if rx < 0.0 || ry < 0.0 || rx >= SYS_MENU_W as f32 || ry >= SYS_MENU_H as f32 {
        return None;
    }
    for row in &SYS_MENU_ROWS {
        if ry >= row.y as f32 && ry < (row.y + row.h) as f32 {
            return Some(row.action);
        }
    }
    None
}

/// macOS-style System Menu dropdown anchored under the top-left `hirsel` brand pill.
pub fn paint_system_menu(c: &mut Canvas<'_>, theme: &str) {
    let pal = palette_for(theme);
    let w = c.width;
    let h = c.height;

    c.fill_rect(0, 0, w, h, [0, 0, 0, 0]);
    c.fill_rounded_rect(0, 0, w, h, 12.0, pal.paper);
    c.stroke_rounded_rect(0, 0, w, h, 12.0, 1.5, pal.line_strong);

    // Header
    c.fill_circle(16.0, 17.0, 3.4, pal.cobalt);
    let hdr = format!("Hirsel-OS · {}", std::env::consts::ARCH);
    c.draw_text_cy(&FONT_MONO, 27, 4, 24, (w - 10) as i32, &hdr, pal.ink3);
    c.fill_rect(10, 29, w.saturating_sub(20), 1, pal.line);

    // Divider before power actions
    c.fill_rect(10, 127, w.saturating_sub(20), 1, pal.line_strong);

    for row in &SYS_MENU_ROWS {
        let (dot, fg, tint) = match row.action {
            SysMenuAction::Restart => (pal.ochre, pal.ink, None),
            SysMenuAction::Shutdown => (pal.vermilion, pal.vermilion, Some(pal.vermilion_tint)),
            _ => (pal.cobalt, pal.ink, None),
        };
        if let Some(bg) = tint {
            c.fill_rounded_rect(6, row.y, w.saturating_sub(12), row.h, 7.0, bg);
        }
        c.fill_circle(18.0, (row.y + row.h / 2) as f32, 3.2, dot);
        c.draw_text_cy(&FONT_UI, 30, row.y, row.h, (w - 36) as i32, row.label, fg);
        if !row.shortcut.is_empty() {
            let sw = FONT_MONO.measure_width(row.shortcut) as usize;
            c.draw_text_cy(
                &FONT_MONO,
                (w.saturating_sub(sw + 14)) as i32,
                row.y,
                row.h,
                (w - 6) as i32,
                row.shortcut,
                pal.ink3,
            );
        }
    }
}

/// Sleek compositor-owned unforgeable Origin Bar above Isolated Web #2.
pub fn paint_web_origin_bar(c: &mut Canvas<'_>, theme: &str, origin: &str, focused: bool) {
    let pal = palette_for(theme);
    let bar_bg = if focused { pal.ochre_tint } else { pal.paper };
    let border = if focused { pal.ochre } else { pal.line_strong };
    c.fill_rect(0, 0, c.width, c.height, bar_bg);
    c.fill_rect(0, c.height.saturating_sub(1), c.width, 1, border);
    c.fill_circle(14.0, (c.height as f32) * 0.5, 3.5, pal.ochre);

    let mut x = c.draw_text_cy(&FONT_UI, 25, 0, c.height, c.width as i32 - 12, "isolated · ", pal.ink2);
    c.draw_text_cy(&FONT_MONO, x, 0, c.height, c.width as i32 - 110, origin, pal.ink);

    let badge = "zero /_hirsel/*";
    let bw = FONT_MONO.measure_width(badge) as usize;
    if c.width > bw + 260 {
        x = (c.width - bw - 14) as i32;
        c.draw_text_cy(&FONT_MONO, x, 0, c.height, c.width as i32 - 6, badge, pal.ink3);
    }
}

