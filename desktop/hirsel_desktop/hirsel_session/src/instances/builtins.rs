// Built-in `ui@1` and `wm` Hirsel system unit templates seeded into `/data/units/` on boot.

pub const BUILTIN_SYSTEM_UNITS: &[(&str, &str)] = &[
    ("counter", BUILTIN_COUNTER_HIRSEL),
    ("mon", BUILTIN_MON_HIRSEL),
    ("browser", BUILTIN_BROWSER_HIRSEL),
    ("activity", BUILTIN_ACTIVITY_HIRSEL),
    ("wm", BUILTIN_WM_HIRSEL),
];

pub const BUILTIN_COUNTER_HIRSEL: &str = r#"// Built-in Hirsel UI Unit: Interactive Multi-Instance Counter (`ui@1`)
// Try: `spawn counter Work` and `spawn counter Break --in figments`
let mut n = ui.state_u64(ctx, "n", 0u64)
let ev = ui.event(ctx)
if ev == "inc" {
    n = n + 1u64
} else if ev == "dec" {
    if n > 0u64 { n = n - 1u64 }
} else if ev == "reset" {
    n = 0u64
}
ui.set_u64(mut ctx, "n", n)

let default_title = if os.argc(ctx) > 0u64 { os.args(ctx) } else { string.from("Counter") }
let title = ui.state_str(ctx, "title", default_title)
ui.set_str(mut ctx, "title", title)

let mut count_line = string.from("Value: ")
string.push_u64(mut count_line, n)

let mut meta = string.from("Instance ")
string.push(mut meta, ui.instance_id(ctx))
string.push(mut meta, " · ")
string.push(mut meta, ui.renderer(ctx))

let tone = if n == 0u64 { "cobalt" } else if n >= 5u64 { "vermilion" } else { "sap" }
let controls = ui.hstack3(
    8u64,
    ui.button("-1", "dec", "default"),
    ui.button("+1", "inc", "primary"),
    ui.button("Reset", "reset", "danger")
)
let body = ui.vstack4(
    10u64,
    ui.text(take count_line, "title"),
    ui.badge(take meta, tone),
    ui.meter("Progress (0..10)", if n > 10u64 { 100u64 } else { n * 10u64 }, tone),
    take controls
)
ui.render(mut ctx, ui.card(title, tone, take body))
"#;

pub const BUILTIN_MON_HIRSEL: &str = r#"// Built-in Hirsel UI Unit: Live OS Telemetry Monitor (`ui@1`)
let used = os.mem_used_mb(ctx)
let total = os.mem_total_mb(ctx)
let pct = os.mem_used_pct(ctx)
let tone = if pct > 75u64 { "vermilion" } else { "sap" }

let mut ram_line = string.from("RAM ")
string.push_u64(mut ram_line, used)
string.push(mut ram_line, " / ")
string.push_u64(mut ram_line, total)
string.push(mut ram_line, " MB")

let mut proc_line = string.from("Top: ")
string.push(mut proc_line, os.top_proc_name(ctx))
string.push(mut proc_line, " (")
string.push_u64(mut proc_line, os.top_proc_rss_mb(ctx))
string.push(mut proc_line, " MB) · ")
string.push_u64(mut proc_line, os.proc_count(ctx))
string.push(mut proc_line, " tasks")

let mut cpu_badge = string.from("CPUs: ")
string.push_u64(mut cpu_badge, os.num_cpus(ctx))
string.push(mut cpu_badge, " · ")
string.push(mut cpu_badge, os.arch(ctx))

let body = ui.vstack4(
    10u64,
    ui.meter(take ram_line, pct, tone),
    ui.mono(take proc_line),
    ui.hstack2(
        8u64,
        ui.badge(take cpu_badge, "cobalt"),
        ui.badge(os.room(ctx), "ochre")
    ),
    ui.button("Refresh", "refresh", "primary")
)
ui.render(mut ctx, ui.card("Live Monitor", tone, take body))
"#;

pub const BUILTIN_BROWSER_HIRSEL: &str = r#"// Built-in Hirsel UI Unit: Multi-Instance Isolated Browser Pane (`ui@1`)
// Renders a real isolated Chromium Frame inside Flatland (or sandboxed iframe in Figments).
let fallback_url = if os.argc(ctx) > 0u64 {
    os.arg(ctx, 0u64)
} else {
    string.from("http://127.0.0.1:7712/untrusted")
}
let mut url = ui.state_str(ctx, "url", fallback_url)
let ev = ui.event(ctx)
if ev == "go" || ev == "url_submit" {
    let v = ui.event_value(ctx)
    if string.byte_len(v) > 0u64 {
        url = take v
    }
} else if ev == "preset_untrusted" {
    url = string.from("http://127.0.0.1:7712/untrusted")
} else if ev == "preset_home" {
    url = string.from("http://127.0.0.1:7712/")
}
ui.set_str(mut ctx, "url", url)

let bar = ui.hstack3(
    6u64,
    ui.input("url", url, "https://...", "go"),
    ui.button("Go", "go", "primary"),
    ui.button("Sandbox", "preset_untrusted", "default")
)
let surf = ui.surface("browser", ui.instance_id(ctx), url)
let body = ui.vstack2(8u64, take bar, take surf)
ui.render(mut ctx, take body)
"#;

pub const BUILTIN_ACTIVITY_HIRSEL: &str = r#"// Built-in Hirsel UI Unit: Zircon Activity Monitor (`ui@1`)
let used = os.mem_used_mb(ctx)
let total = os.mem_total_mb(ctx)
let pct = os.mem_used_pct(ctx)
let tone = if pct > 80u64 { "vermilion" } else if pct > 60u64 { "ochre" } else { "sap" }

let mut ram_lbl = string.from("Zircon RAM: ")
string.push_u64(mut ram_lbl, used)
string.push(mut ram_lbl, " / ")
string.push_u64(mut ram_lbl, total)
string.push(mut ram_lbl, " MB")

let mut up_lbl = string.from("Uptime ")
string.push_u64(mut up_lbl, os.uptime_sec(ctx))
string.push(mut up_lbl, "s")

let mut tasks_lbl = string.from("Tasks: ")
string.push_u64(mut tasks_lbl, os.proc_count(ctx))

let mut headers = ui.list()
ui.push(mut headers, "Metric")
ui.push(mut headers, "Value")

let mut rows = ui.list()
let mut r1 = ui.list()
ui.push(mut r1, "Top Process")
ui.push(mut r1, os.top_proc_name(ctx))
ui.push(mut rows, ui.row(take r1))

let mut r2 = ui.list()
ui.push(mut r2, "Top RSS")
let mut rss_s = ui.u64_str(os.top_proc_rss_mb(ctx))
string.push(mut rss_s, " MB")
ui.push(mut r2, take rss_s)
ui.push(mut rows, ui.row(take r2))

let mut r3 = ui.list()
ui.push(mut r3, "Focused")
ui.push(mut r3, os.focused(ctx))
ui.push(mut rows, ui.row(take r3))

let mut r4 = ui.list()
ui.push(mut r4, "Scale")
let mut sc_s = ui.u64_str(os.ui_scale(ctx))
string.push(mut sc_s, "%")
ui.push(mut r4, take sc_s)
ui.push(mut rows, ui.row(take r4))

let body = ui.vstack4(
    10u64,
    ui.hstack3(
        8u64,
        ui.badge(take tasks_lbl, "cobalt"),
        ui.badge(take up_lbl, "sap"),
        ui.button("Refresh", "refresh", "primary")
    ),
    ui.meter(take ram_lbl, pct, tone),
    ui.table(take headers, take rows),
    ui.mono(os.arch(ctx))
)
ui.render(mut ctx, ui.card("Zircon Activity", tone, take body))
"#;

pub const BUILTIN_WM_HIRSEL: &str = r#"// Built-in Live-Editable Hirsel Window Manager (`wm@1`)
// Inspect via `source wm` or hot-swap live via `:paste wm` in `hirsel-repl`!
// Protected by the OS non-brickable invariant guard (in-bounds, disjoint, SAS lockdown).
fn rect_json(x: u64, y: u64, w: u64, h: u64) -> String {
    let mut s = string.from("{\"x\":")
    string.push_u64(mut s, x)
    string.push(mut s, ",\"y\":")
    string.push_u64(mut s, y)
    string.push(mut s, ",\"w\":")
    string.push_u64(mut s, w)
    string.push(mut s, ",\"h\":")
    string.push_u64(mut s, h)
    string.push(mut s, "}")
    take s
}

let sw = os.field_u64(ctx, "width")
let sh = os.field_u64(ctx, "height")
let top_h = os.field_u64(ctx, "top_bar_h")
let split_x = os.field_u64(ctx, "split_x_pct")
let split_y = os.field_u64(ctx, "split_y_pct")
let sas = os.field_bool(ctx, "sas_active")
let req_focus = os.field(ctx, "focused")
let show_dev = os.field_bool(ctx, "show_dev")
let show_act = os.field_bool(ctx, "show_activity")
let show_web = os.field_bool(ctx, "show_web")
let pane_count = os.field_u64(ctx, "pane_count")

let gap = 8u64
let work_y = top_h + gap
let work_h = if sh > work_y + gap { sh - work_y - gap } else { 200u64 }
let work_w = if sw > gap * 2u64 { sw - gap * 2u64 } else { 400u64 }

let mut right_count = pane_count
if show_dev { right_count += 1u64 }
if show_act { right_count += 1u64 }
if show_web { right_count += 1u64 }

let fig_w = if right_count == 0u64 {
    work_w
} else {
    let clamped = if split_x < 25u64 { 25u64 } else if split_x > 75u64 { 75u64 } else { split_x }
    (work_w - gap) * clamped / 100u64
}
let right_x = gap + fig_w + gap
let right_w = if work_w > fig_w + gap { work_w - fig_w - gap } else { 200u64 }

let mut buf = string.from("{\"capture_allowed\":")
string.push(mut buf, if sas { "false" } else { "true" })
string.push(mut buf, ",\"focused\":\"")
string.push(mut buf, if sas { "trusted_chrome" } else { os.json_escape(req_focus) })
string.push(mut buf, "\",\"top_badge\":\"wm@hirsel\",\"figments\":")
string.push(mut buf, rect_json(gap, work_y, fig_w, work_h))

if right_count > 0u64 {
    let total_gaps = (right_count - 1u64) * gap
    let avail_h = if work_h > total_gaps { work_h - total_gaps } else { 128u64 }
    let mut cur_y = work_y
    let mut idx = 0u64

    // Helper: split evenly across right_count slots (or honor split_y when exactly 2 slots)
    let clamped_y = if split_y < 25u64 { 25u64 } else if split_y > 75u64 { 75u64 } else { split_y }

    if show_dev {
        let h = if right_count == 1u64 {
            avail_h
        } else if right_count == 2u64 && idx == 0u64 {
            avail_h * clamped_y / 100u64
        } else if idx + 1u64 == right_count {
            work_y + work_h - cur_y
        } else {
            avail_h / right_count
        }
        string.push(mut buf, ",\"vm_dev\":")
        string.push(mut buf, rect_json(right_x, cur_y, right_w, h))
        cur_y = cur_y + h + gap
        idx += 1u64
    }

    if show_act {
        let h = if right_count == 1u64 {
            avail_h
        } else if right_count == 2u64 && idx == 0u64 {
            avail_h * clamped_y / 100u64
        } else if idx + 1u64 == right_count {
            work_y + work_h - cur_y
        } else {
            avail_h / right_count
        }
        string.push(mut buf, ",\"activity\":")
        string.push(mut buf, rect_json(right_x, cur_y, right_w, h))
        cur_y = cur_y + h + gap
        idx += 1u64
    }

    if show_web {
        let h = if right_count == 1u64 {
            avail_h
        } else if right_count == 2u64 && idx == 0u64 {
            avail_h * clamped_y / 100u64
        } else if idx + 1u64 == right_count {
            work_y + work_h - cur_y
        } else {
            avail_h / right_count
        }
        string.push(mut buf, ",\"web\":")
        string.push(mut buf, rect_json(right_x, cur_y, right_w, h))
        cur_y = cur_y + h + gap
        idx += 1u64
    }

    string.push(mut buf, ",\"panes\":[")
    let mut pi = 0u64
    while pi < pane_count {
        if pi > 0u64 {
            string.push(mut buf, ",")
        }
        let mut pkey = string.from("pane")
        string.push_u64(mut pkey, pi)
        let pid = os.field(ctx, take pkey)
        let h = if right_count == 1u64 {
            avail_h
        } else if right_count == 2u64 && idx == 0u64 {
            avail_h * clamped_y / 100u64
        } else if idx + 1u64 == right_count {
            work_y + work_h - cur_y
        } else {
            avail_h / right_count
        }
        string.push(mut buf, "{\"id\":\"")
        string.push(mut buf, os.json_escape(pid))
        string.push(mut buf, "\",\"x\":")
        string.push_u64(mut buf, right_x)
        string.push(mut buf, ",\"y\":")
        string.push_u64(mut buf, cur_y)
        string.push(mut buf, ",\"w\":")
        string.push_u64(mut buf, right_w)
        string.push(mut buf, ",\"h\":")
        string.push_u64(mut buf, h)
        string.push(mut buf, "}")
        cur_y = cur_y + h + gap
        idx += 1u64
        pi += 1u64
    }
    string.push(mut buf, "]")
} else {
    string.push(mut buf, ",\"panes\":[]")
}

string.push(mut buf, "}")
os.emit_json(mut ctx, take buf)
"#;
