use super::pipeline::val_as_str;
use serde_json::Value;

fn truncate_cell(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    if max <= 1 {
        return s.chars().take(max).collect();
    }
    let mut out: String = s.chars().take(max - 1).collect();
    out.push('~');
    out
}

pub fn format_repl_value(val: &Value, cols: usize) -> String {
    let ok = val.get("ok").and_then(|v| v.as_bool()).unwrap_or(true);
    if !ok {
        let mut errs: Vec<String> = Vec::new();
        if let Some(diags) = val.get("diagnostics").and_then(|v| v.as_array()) {
            for d in diags {
                if let Some(s) = d.as_str() {
                    errs.push(s.to_string());
                } else if let Some(msg) = d.get("message").and_then(|m| m.as_str()) {
                    errs.push(msg.to_string());
                } else {
                    errs.push(d.to_string());
                }
            }
        }
        if let Some(e) = val.get("error").and_then(|v| v.as_str()) {
            errs.push(e.to_string());
        }
        if !errs.is_empty() {
            return errs.join("\n");
        }
        return format_table_width(val, false, cols);
    }

    // `:paste` buffered line -> stay silent while collecting pasted lines
    if val.get("paste_buffered").and_then(|v| v.as_bool()) == Some(true) {
        return String::new();
    }
    if val.get("paste_started").and_then(|v| v.as_bool()) == Some(true) {
        return match val.get("target_unit").and_then(|v| v.as_str()) {
            Some(u) => format!(
                "Paste mode (target unit `{u}`) — paste Hirsel code, then type `:end` (or Ctrl-D) to compile, `:cancel` (or Ctrl-C) to abort."
            ),
            None => "Paste mode — paste Hirsel code, then type `:end` (or Ctrl-D) to run, `:cancel` (or Ctrl-C) to abort.".to_string(),
        };
    }
    if val.get("paste_cancelled").and_then(|v| v.as_bool()) == Some(true) {
        return "paste cancelled".to_string();
    }
    // `:help` -> full command table
    if let Some(cmds) = val.get("commands") {
        return format_table_width(cmds, false, cols);
    }
    // `:units` -> full units table
    if let Some(units) = val.get("units") {
        return format_table_width(units, false, cols);
    }
    // `:show` -> full accumulated Hirsel source
    if let Some(src) = val.get("source").and_then(|v| v.as_str()) {
        return if src.trim().is_empty() {
            "(REPL buffer empty)".to_string()
        } else {
            src.to_string()
        };
    }
    // `:exit`
    if let Some(note) = val.get("note").and_then(|v| v.as_str()) {
        return note.to_string();
    }
    // `:clear`
    if val.get("cleared").and_then(|v| v.as_bool()) == Some(true) {
        return "cleared REPL buffer".to_string();
    }
    // `:undo`
    if let Some(popped) = val.get("popped") {
        return match popped.as_str() {
            Some(s) => format!("undo: removed `{s}`"),
            None => "nothing to undo".to_string(),
        };
    }
    // `:drop <name>`
    if let Some(dropped) = val.get("dropped").and_then(|v| v.as_str()) {
        return format!("dropped unit `{dropped}`");
    }
    // `:unit <name>` compilation result (`unit` is an object)
    if let Some(u) = val.get("unit").and_then(|v| v.as_object()) {
        let name = u.get("name").and_then(|v| v.as_str()).unwrap_or("unit");
        let fns = u.get("functions").and_then(|v| v.as_u64()).unwrap_or(0);
        let cms = val.get("compile_ms").and_then(|v| v.as_u64()).unwrap_or(0);
        return format!(
            "compiled unit `{name}` ({fns} IR fns, {cms}ms) — run `{name} [args...]` here or in hirsel-sh"
        );
    }
    // `kind == "decl"` or `"binding"`
    if let Some(kind) = val.get("kind").and_then(|v| v.as_str()) {
        let mut lines: Vec<String> = Vec::new();
        if let Some(logs) = val.get("logs").and_then(|v| v.as_array()) {
            for l in logs {
                if let Some(s) = l.as_str() {
                    lines.push(s.to_string());
                }
            }
        }
        let cms = val.get("compile_ms").and_then(|v| v.as_u64()).unwrap_or(0);
        if kind == "decl" {
            let n = val.get("decls_count").and_then(|v| v.as_u64()).unwrap_or(0);
            lines.push(format!("ok · decl #{n} ({cms}ms)"));
        } else {
            let n = val.get("stmts_count").and_then(|v| v.as_u64()).unwrap_or(0);
            let rms = val.get("run_ms").and_then(|v| v.as_u64()).unwrap_or(0);
            lines.push(format!("ok · binding #{n} ({cms}ms compile, {rms}ms run)"));
        }
        return lines.join("\n");
    }
    // Unit run (`unit` is a string) or regular statement evaluation
    if let Some(jout) = val.get("json_out").filter(|v| !v.is_null()) {
        return format_table_width(jout, false, cols);
    }
    if let Some(logs) = val.get("logs").and_then(|v| v.as_array()) {
        let printed: Vec<&str> = logs.iter().filter_map(|v| v.as_str()).collect();
        if !printed.is_empty() {
            return printed.join("\n");
        }
    }
    let cms = val.get("compile_ms").and_then(|v| v.as_u64()).unwrap_or(0);
    let rms = val.get("run_ms").and_then(|v| v.as_u64()).unwrap_or(0);
    if let Some(uname) = val.get("unit").and_then(|v| v.as_str()) {
        return format!("ok · `{uname}` ({cms}ms compile, {rms}ms run)");
    }
    format!("ok ({cms}ms compile, {rms}ms run)")
}

pub fn format_table_width(val: &Value, force_json: bool, cols_width: usize) -> String {
    if force_json {
        return serde_json::to_string_pretty(val).unwrap_or_else(|_| val.to_string());
    }
    let term_w = cols_width.clamp(32, 320);
    match val {
        Value::Null => "(empty)".to_string(),
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => val_as_str(&Value::Number(n.clone())),
        Value::Object(map) => {
            if map.is_empty() {
                return "{}".to_string();
            }
            let max_k_cap = (term_w / 3).clamp(12, 30);
            let max_k = map
                .keys()
                .map(|k| k.chars().count())
                .max()
                .unwrap_or(4)
                .clamp(4, max_k_cap);
            let max_v = term_w.saturating_sub(max_k + 2).max(16);
            let mut lines = Vec::new();
            for (k, v) in map {
                let vstr = match v {
                    Value::Array(a) => format!("[{} items]", a.len()),
                    Value::Object(m) => format!("{{{} keys}}", m.len()),
                    _ => truncate_cell(&val_as_str(v), max_v),
                };
                lines.push(format!("{:<width$}  {}", truncate_cell(k, max_k), vstr, width = max_k));
            }
            lines.join("\n")
        }
        Value::Array(arr) => {
            if arr.is_empty() {
                return "(0 rows)".to_string();
            }
            let all_objs = arr.iter().all(|v| v.is_object());
            if !all_objs {
                let max_cell = term_w.saturating_sub(4).max(20);
                return arr
                    .iter()
                    .enumerate()
                    .map(|(i, v)| format!("{i:>2}  {}", truncate_cell(&val_as_str(v), max_cell)))
                    .collect::<Vec<_>>()
                    .join("\n");
            }
            let max_cols = if term_w >= 120 {
                10
            } else if term_w >= 80 {
                7
            } else {
                5
            };
            let mut cols: Vec<String> = Vec::new();
            if let Some(Value::Object(first)) = arr.first() {
                for k in first.keys() {
                    if cols.len() < max_cols {
                        cols.push(k.clone());
                    }
                }
            }
            if cols.is_empty() {
                return "(0 columns)".to_string();
            }
            // Start from natural column widths (no arbitrary 18-char cap!).
            let mut widths: Vec<usize> = cols.iter().map(|c| c.chars().count().max(1)).collect();
            for row in arr {
                for (ci, col) in cols.iter().enumerate() {
                    let cell = row.get(col).map(val_as_str).unwrap_or_default();
                    widths[ci] = widths[ci].max(cell.chars().count());
                }
            }
            // Proportionally shrink only the widest columns if total width exceeds terminal width.
            let sep_w = cols.len().saturating_sub(1) * 2;
            let budget = term_w.saturating_sub(sep_w).max(cols.len() * 4);
            let mut total_w: usize = widths.iter().sum();
            while total_w > budget {
                let Some((widest_i, _)) = widths
                    .iter()
                    .enumerate()
                    .filter(|(_, w)| **w > 4)
                    .max_by_key(|(_, w)| **w)
                else {
                    break;
                };
                widths[widest_i] -= 1;
                total_w -= 1;
            }

            let mut lines = Vec::with_capacity(arr.len() + 2);
            let hdr = cols
                .iter()
                .enumerate()
                .map(|(i, c)| format!("{:<w$}", truncate_cell(c, widths[i]), w = widths[i]))
                .collect::<Vec<_>>()
                .join("  ");
            let sep = widths
                .iter()
                .map(|w| "-".repeat(*w))
                .collect::<Vec<_>>()
                .join("  ");
            lines.push(hdr);
            lines.push(sep);
            for row in arr {
                let r = cols
                    .iter()
                    .enumerate()
                    .map(|(i, c)| {
                        let cell = row.get(c).map(val_as_str).unwrap_or_default();
                        format!("{:<w$}", truncate_cell(&cell, widths[i]), w = widths[i])
                    })
                    .collect::<Vec<_>>()
                    .join("  ");
                lines.push(r);
            }
            lines.join("\n")
        }
    }
}

