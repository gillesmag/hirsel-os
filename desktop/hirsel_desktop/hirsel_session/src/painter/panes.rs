use super::chrome::fmt_dollars;
use super::{Canvas, palette_for};
use crate::activity::ActivitySnapshot;
use crate::apps::LiveActivityView;
use crate::places_client::ScenePlan;
use crate::shell::ShellState;
use crate::ui_fonts::{FONT_MONO, FONT_TITLE, FONT_UI};

pub fn shell_cols_for_width(pane_w: u32) -> usize {
    let usable = (pane_w as usize).saturating_sub(28);
    let cell_10 = (FONT_MONO.measure_width("MMMMMMMMMM") as usize).max(10);
    ((usable * 10) / cell_10).clamp(32, 240)
}

/// Structured Hirsel System Shell (`hirsel-sh`) Flatland split pane with optional Linux `vm-dev` passthrough.
pub fn paint_shell_pane(
    c: &mut Canvas<'_>,
    plan: &ScenePlan,
    theme: &str,
    shell: &ShellState,
    vm_ready: bool,
) {
    let pal = palette_for(theme);
    let focused = plan.focused == "vm_dev";

    c.fill_rect(0, 0, c.width, c.height, pal.paper);

    // Subtle 32px frameless top strip
    let hdr_h = 32usize;
    c.fill_rect(0, 0, c.width, hdr_h, pal.raised);
    c.fill_rect(0, hdr_h - 1, c.width, 1, pal.line);

    let dot_col = if shell.paste_active {
        pal.ochre
    } else if shell.repl_active {
        pal.cobalt
    } else if focused {
        pal.sap
    } else {
        pal.cobalt
    };
    c.fill_circle(16.0, (hdr_h as f32) * 0.5, 3.5, dot_col);
    c.draw_text_cy(
        &FONT_UI,
        27,
        0,
        hdr_h,
        180,
        if shell.paste_active {
            "Hirsel Paste"
        } else if shell.repl_active {
            "Hirsel REPL"
        } else {
            "System Shell"
        },
        pal.ink,
    );

    let vm_tag = if vm_ready { "vm-dev ready" } else { std::env::consts::ARCH };
    let meta = if shell.paste_active {
        "PASTE MODE · :end to run · :cancel to abort".to_string()
    } else if shell.repl_active {
        format!("hirsel-repl · {} units · :paste · :unit <name> · :exit", shell.units_count)
    } else if shell.units_count > 0 {
        format!("hirsel-sh · {} defs · {} units · {vm_tag}", shell.defs.len(), shell.units_count)
    } else {
        format!("hirsel-sh · {} defs · {vm_tag}", shell.defs.len())
    };
    let mw = FONT_MONO.measure_width(&meta) as usize;
    if c.width > mw + 120 {
        c.draw_text_cy(
            &FONT_MONO,
            (c.width - mw - 14) as i32,
            0,
            hdr_h,
            c.width as i32 - 8,
            &meta,
            pal.ink3,
        );
    }

    // Structured output scrollback rendered in anti-aliased Fragment Mono
    let pad_x = 14usize;
    let pad_y = hdr_h + 10;
    let prompt_h = 36usize;
    let row_h = (FONT_MONO.line_height as usize).max(14);
    let avail_h = c.height.saturating_sub(pad_y + prompt_h + 8);
    let max_rows = (avail_h / row_h).max(1);
    let total = shell.output_lines.len();
    let start = total.saturating_sub(max_rows);
    let max_x = c.width.saturating_sub(pad_x) as i32;

    for (i, line) in shell.output_lines[start..].iter().enumerate() {
        let baseline_y = (pad_y + i * row_h) as i32 + FONT_MONO.cap_height + 2;
        let col = if line.starts_with("› ") || line.starts_with("> ") {
            pal.sap
        } else if line.starts_with("err:") || line.starts_with("[err]") {
            pal.vermilion
        } else if line.starts_with("---") || line.starts_with("===") {
            pal.ink3
        } else if line.starts_with("hirsel-sh ") {
            pal.cobalt
        } else {
            pal.ink
        };
        c.draw_text_aa(&FONT_MONO, pad_x as i32, baseline_y, max_x, line, col);
    }

    // Floating prompt capsule at bottom of shell pane
    let py = c.height.saturating_sub(prompt_h + 6);
    let pw = c.width.saturating_sub(24);
    c.fill_rounded_rect(12, py, pw, 28, 9.0, pal.sunk);
    c.stroke_rounded_rect(
        12,
        py,
        pw,
        28,
        9.0,
        1.0,
        if focused { pal.sap } else { pal.line },
    );
    let prompt_label = if shell.paste_active {
        "paste │"
    } else if shell.repl_active {
        "hirsel-repl ›"
    } else {
        "hirsel-sh ›"
    };
    let prompt_col = if shell.paste_active {
        pal.ochre
    } else if shell.repl_active {
        pal.cobalt
    } else {
        pal.sap
    };
    let x_after = c.draw_text_cy(&FONT_MONO, 20, py, 28, 128, prompt_label, prompt_col);
    let cursor = if focused { "_" } else { "" };
    let line = format!(" {}{cursor}", shell.input);
    c.draw_text_cy(&FONT_MONO, x_after + 2, py, 28, (12 + pw - 10) as i32, &line, pal.ink);
}

/// Real Zircon Activity Manager Flatland split pane (kernel RAM, per-CPU load, sortable process table,
/// PLUS live-editable Hirsel banner & alert highlights from `/data/apps/activity/current.hirsel`).
pub fn paint_activity_pane(
    c: &mut Canvas<'_>,
    plan: &ScenePlan,
    theme: &str,
    snap: &ActivitySnapshot,
    live_view: &LiveActivityView,
) {
    let pal = palette_for(theme);
    let focused = plan.focused == "activity";

    c.fill_rect(0, 0, c.width, c.height, pal.paper);

    // 32px Header strip
    let hdr_h = 32usize;
    c.fill_rect(0, 0, c.width, hdr_h, pal.raised);
    c.fill_rect(0, hdr_h - 1, c.width, 1, pal.line);

    c.fill_circle(16.0, (hdr_h as f32) * 0.5, 3.5, if focused { pal.cobalt } else { pal.sap });
    c.draw_text_cy(&FONT_UI, 27, 0, hdr_h, 190, "Activity Manager", pal.ink);

    let meta = format!("{} · up {}s · sort:{}", snap.arch, snap.uptime_sec, snap.sort_by);
    let mw = FONT_MONO.measure_width(&meta) as usize;
    if c.width > mw + 150 {
        c.draw_text_cy(
            &FONT_MONO,
            (c.width - mw - 14) as i32,
            0,
            hdr_h,
            c.width as i32 - 8,
            &meta,
            pal.ink3,
        );
    }

    // Telemetry summary cards (RAM + CPU): y = 40..104
    let pad = 12usize;
    let gap = 10usize;
    let card_y = hdr_h + 8;
    let card_h = 64usize;
    let half_w = c.width.saturating_sub(pad * 2 + gap) / 2;

    // Left Card: Kernel Memory
    c.fill_rounded_rect(pad, card_y, half_w, card_h, 10.0, pal.raised);
    c.stroke_rounded_rect(pad, card_y, half_w, card_h, 10.0, 1.0, pal.line);
    let mem_title = format!(
        "RAM {:.0}/{:.0}M ({:.0}%)",
        snap.memory.used_mb, snap.memory.total_mb, snap.memory.used_pct
    );
    c.draw_text_cy(&FONT_UI, (pad + 10) as i32, card_y + 4, 20, (pad + half_w - 8) as i32, &mem_title, pal.ink);

    let bar_x = pad + 10;
    let bar_y = card_y + 28;
    let bar_w = half_w.saturating_sub(20);
    c.fill_rounded_rect(bar_x, bar_y, bar_w, 8, 4.0, pal.sunk);
    let mem_frac = (snap.memory.used_pct / 100.0).clamp(0.0, 1.0);
    let fill_w = ((bar_w as f32) * mem_frac).round() as usize;
    let mem_col = if snap.memory.used_pct > 85.0 { pal.vermilion } else { pal.cobalt };
    if fill_w > 2 {
        c.fill_rounded_rect(bar_x, bar_y, fill_w.min(bar_w), 8, 4.0, mem_col);
    }
    let vmo_mb = snap.memory.vmo_bytes as f64 / (1024.0 * 1024.0);
    let wired_mb = snap.memory.wired_bytes as f64 / (1024.0 * 1024.0);
    let fxfs_kb = snap.storage_total_bytes / 1024;
    let mem_sub = format!("VMO {vmo_mb:.0}M · Wired {wired_mb:.0}M · /data {fxfs_kb}K");
    c.draw_text_cy(&FONT_MONO, (pad + 10) as i32, card_y + 40, 20, (pad + half_w - 8) as i32, &mem_sub, pal.ink3);

    // Right Card: Kernel Per-CPU Load
    let rx = pad + half_w + gap;
    c.fill_rounded_rect(rx, card_y, half_w, card_h, 10.0, pal.raised);
    c.stroke_rounded_rect(rx, card_y, half_w, card_h, 10.0, 1.0, pal.line);
    let cpu_title = format!("CPU ({}c)  {:.1}%", snap.num_cpus, snap.avg_cpu_pct);
    c.draw_text_cy(&FONT_UI, (rx + 10) as i32, card_y + 4, 20, (rx + half_w - 8) as i32, &cpu_title, pal.ink);

    let show_cpus = snap.cpus.len().min(6);
    if show_cpus > 0 {
        let bw = (half_w.saturating_sub(20 + (show_cpus - 1) * 5)) / show_cpus;
        for (i, core) in snap.cpus.iter().take(show_cpus).enumerate() {
            let bx = rx + 10 + i * (bw + 5);
            let by = card_y + 28;
            let bh = 24usize;
            c.fill_rounded_rect(bx, by, bw, bh, 4.0, pal.sunk);
            let fh = ((bh as f32) * (core.busy_pct / 100.0).clamp(0.0, 1.0)).round() as usize;
            if fh > 1 {
                let col = if core.busy_pct > 80.0 { pal.vermilion } else { pal.sap };
                c.fill_rounded_rect(bx, by + bh - fh, bw, fh, 4.0, col);
            }
        }
    } else {
        c.draw_text_cy(&FONT_MONO, (rx + 10) as i32, card_y + 30, 20, (rx + half_w - 8) as i32, "sampling kernel stats...", pal.ink3);
    }

    // Process Table Header (y = 112..132)
    let hdr_row_y = 112usize;
    c.fill_rect(0, hdr_row_y, c.width, 20, pal.sunk);
    c.fill_rect(0, hdr_row_y + 19, c.width, 1, pal.line);

    let col_name = 16i32;
    let col_koid = (c.width as i32 - 220).max(145);
    let col_thr = (c.width as i32 - 156).max(200);
    let col_rss = (c.width as i32 - 118).max(230);
    let col_cpu = (c.width as i32 - 58).max(280);

    c.draw_text_cy(&FONT_MONO, col_name, hdr_row_y, 20, col_koid - 6, "PROCESS", pal.ink3);
    if c.width >= 320 {
        c.draw_text_cy(&FONT_MONO, col_koid, hdr_row_y, 20, col_thr - 4, "KOID", pal.ink3);
        c.draw_text_cy(&FONT_MONO, col_thr, hdr_row_y, 20, col_rss - 4, "THR", pal.ink3);
        c.draw_text_cy(&FONT_MONO, col_rss, hdr_row_y, 20, col_cpu - 4, "RSS", pal.ink3);
        c.draw_text_cy(&FONT_MONO, col_cpu, hdr_row_y, 20, c.width as i32 - 6, "CPU", pal.ink3);
    }

    // Process Rows (y = 132 + idx * 22 — kept in exact sync with script.rs!)
    let table_y = 132usize;
    let row_h = 22usize;
    let footer_h = 28usize;
    for (idx, p) in snap.processes.iter().enumerate() {
        let ry = table_y + idx * row_h;
        if ry + row_h > c.height.saturating_sub(footer_h + 4) {
            break;
        }
        let selected = idx == snap.selected_idx;
        let alerted = live_view.alerts.iter().any(|a| a.target == p.name);
        if selected {
            c.fill_rounded_rect(8, ry + 1, c.width.saturating_sub(16), row_h - 2, 6.0, pal.cobalt_tint);
            c.fill_rect(8, ry + 4, 3, row_h - 8, pal.cobalt);
        } else if alerted {
            c.fill_rounded_rect(8, ry + 1, c.width.saturating_sub(16), row_h - 2, 6.0, pal.ochre_tint);
            c.fill_rect(8, ry + 4, 3, row_h - 8, pal.ochre);
        }
        let dot = if p.status != "running" {
            pal.vermilion
        } else if alerted {
            pal.ochre
        } else {
            pal.sap
        };
        c.fill_circle(16.0, (ry + row_h / 2) as f32, 2.8, dot);
        c.draw_text_cy(
            &FONT_MONO,
            24,
            ry,
            row_h,
            col_koid - 8,
            &p.name,
            if selected { pal.ink } else { pal.ink2 },
        );
        if c.width >= 320 {
            let koid_s = if p.koid > 0 { format!("{}", p.koid) } else { p.tier.clone() };
            let thr_s = if p.threads > 0 { format!("{}", p.threads) } else { "-".to_string() };
            let rss_s = if p.rss_bytes > 0 { format!("{:.1}M", p.rss_mb) } else { "-".to_string() };
            let cpu_s = if p.koid > 0 { format!("{}ms", p.cpu_ms) } else { "-".to_string() };
            c.draw_text_cy(&FONT_MONO, col_koid, ry, row_h, col_thr - 4, &koid_s, pal.ink3);
            c.draw_text_cy(&FONT_MONO, col_thr, ry, row_h, col_rss - 4, &thr_s, pal.ink3);
            c.draw_text_cy(&FONT_MONO, col_rss, ry, row_h, col_cpu - 4, &rss_s, pal.ink);
            c.draw_text_cy(&FONT_MONO, col_cpu, ry, row_h, c.width as i32 - 6, &cpu_s, pal.ink2);
        }
    }

    // Footer strip: live Hirsel-computed banner (from `/data/apps/activity/current.hirsel`) + hotkeys
    let fy = c.height.saturating_sub(footer_h);
    c.fill_rect(0, fy, c.width, footer_h, pal.raised);
    c.fill_rect(0, fy, c.width, 1, pal.line);
    let footer_txt = if !live_view.alerts.is_empty() {
        format!(
            "[!] {} · {}",
            live_view.alerts[0].message,
            if live_view.banner.is_empty() { "[R]efresh [S]ort [K]Restart" } else { live_view.banner.as_str() }
        )
    } else if !live_view.banner.is_empty() {
        format!("{} · [R]efresh [S]ort [K]Restart", live_view.banner)
    } else {
        "[R] Refresh   [S] Sort   [Up/Dn] Select   [K] Restart Place".to_string()
    };
    let fcol = if !live_view.alerts.is_empty() { pal.ochre } else { pal.ink3 };
    c.draw_text_cy(&FONT_MONO, 14, fy, footer_h, c.width as i32 - 12, &footer_txt, fcol);
}

/// Topmost Protected Approval Ceremony / SAS Vault Modal (rounded alpha-blended obsidian card).
pub fn paint_ceremony_card(
    c: &mut Canvas<'_>,
    plan: &ScenePlan,
    sas_host: &str,
    sas_secret_len: usize,
    sas_status: &str,
) {
    let is_outbox = plan.outbox.status == "staged";
    let pal = palette_for("darkroom");

    c.fill_rect(0, 0, c.width, c.height, [0, 0, 0, 0]);

    let w = c.width;
    let h = c.height;
    c.fill_rounded_rect(0, 0, w, h, 16.0, pal.paper);
    c.stroke_rounded_rect(0, 0, w, h, 16.0, 2.0, pal.vermilion);

    // Header band
    c.fill_rounded_rect(16, 14, w.saturating_sub(32), 38, 10.0, pal.vermilion_tint);
    c.fill_circle(32.0, 33.0, 4.0, pal.vermilion);
    let title = if is_outbox {
        "Approval Ceremony · Protected Outbox"
    } else {
        "Secure Vault (SAS) · Direct Keyboard"
    };
    c.draw_text_cy(&FONT_TITLE, 45, 14, 38, w as i32 - 24, title, pal.ink);

    c.draw_text_cy(
        &FONT_UI,
        20,
        58,
        22,
        w as i32 - 20,
        "Compositor-owned trusted chrome · Screen capture disabled",
        pal.ink3,
    );
    c.fill_rect(20, 84, w.saturating_sub(40), 1, pal.line);

    if is_outbox {
        let rows = [
            ("Effect", format!("#{}", plan.outbox.id), pal.ink),
            ("Target", plan.outbox.target.clone(), pal.cobalt),
            ("Action", plan.outbox.summary.clone(), pal.ochre),
            ("Digest", format!("0x{:08X}", plan.outbox.digest), pal.sap),
            (
                "Budget",
                format!(
                    "{}  (spent {} / {})",
                    fmt_dollars(plan.outbox.cost_micros),
                    fmt_dollars(plan.bank_spent_micros),
                    fmt_dollars(plan.bank_limit_micros)
                ),
                pal.ink,
            ),
        ];
        for (idx, (k, v, vcol)) in rows.iter().enumerate() {
            let ry = 94 + idx * 25;
            c.draw_text_cy(&FONT_UI, 22, ry, 20, 96, k, pal.ink3);
            c.draw_text_cy(&FONT_MONO, 102, ry, 20, w as i32 - 22, v, *vcol);
        }

        let by = h.saturating_sub(60);
        c.fill_rounded_rect(18, by, 244, 40, 10.0, pal.sap_tint);
        c.stroke_rounded_rect(18, by, 244, 40, 10.0, 1.5, pal.sap);
        c.draw_text_center(&FONT_UI, 18, by, 244, 40, "[Enter] Approve Hash", pal.ink);

        c.fill_rounded_rect(276, by, 266, 40, 10.0, pal.vermilion_tint);
        c.stroke_rounded_rect(276, by, 266, 40, 10.0, 1.5, pal.vermilion);
        c.draw_text_center(&FONT_UI, 276, by, 266, 40, "[Esc] Deny Effect", pal.ink);
    } else {
        c.draw_text_cy(
            &FONT_UI,
            20,
            92,
            22,
            w as i32 - 20,
            "Seals straight to isolated egress_gw.cm over private FIDL.",
            pal.ink2,
        );
        c.draw_text_cy(&FONT_UI, 20, 118, 22, 110, "Host [Tab]", pal.ink3);
        c.draw_text_cy(&FONT_MONO, 112, 118, 22, w as i32 - 22, sas_host, pal.cobalt);

        c.fill_rounded_rect(20, 148, w.saturating_sub(40), 34, 10.0, pal.sunk);
        c.stroke_rounded_rect(20, 148, w.saturating_sub(40), 34, 10.0, 1.0, pal.vermilion);
        let stars: String = "*".repeat(sas_secret_len.min(36));
        let mask_line = format!("Key   {stars}_");
        c.draw_text_cy(&FONT_MONO, 32, 148, 34, w as i32 - 30, &mask_line, pal.sap);

        let status_line = if sas_status.is_empty() {
            format!(
                "Caretaker: {} · Approved: {} · Powerbox: {}",
                if plan.agent_conn { "active" } else { "revoked" },
                plan.approved,
                plan.powerbox_transfers
            )
        } else {
            sas_status.to_string()
        };
        c.draw_text_cy(&FONT_UI, 20, 194, 22, w as i32 - 20, &status_line, pal.ochre);

        let by = h.saturating_sub(60);
        c.fill_rounded_rect(18, by, 244, 40, 10.0, pal.sap_tint);
        c.stroke_rounded_rect(18, by, 244, 40, 10.0, 1.5, pal.sap);
        c.draw_text_center(&FONT_UI, 18, by, 244, 40, "[Enter] Seal Key", pal.ink);

        c.fill_rounded_rect(276, by, 266, 40, 10.0, pal.raised);
        c.stroke_rounded_rect(276, by, 266, 40, 10.0, 1.0, pal.line_strong);
        c.draw_text_center(&FONT_UI, 276, by, 266, 40, "[F6 / Esc] Close", pal.ink2);
    }
}
