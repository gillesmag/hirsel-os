// Structured Hirsel System Shell (`hirsel-sh`).
//
// Nushell-inspired structured command language with:
//   - Typed JSON tables & records + real pipeline stages:
//       `| where <field> <op> <val>`
//       `| sort <field> [asc|desc]`
//       `| select <f1,f2,...>`
//       `| first <n>` / `| last <n>`
//       `| count` / `| get <field>` / `| json`
//   - User-defined commands & aliases persisted on Fxfs (`/data/shell.json`):
//       `def <name> = <pipeline>`
//       `undef <name>`
//       `defs`
//   - Deep OS builtins (`ps`, `mem`, `cpu`, `fs`, `net`, `rooms`, `scale`,
//     `board`, `tree`, `apps`, `tell ...`, `js ...`, `agent ...`, `egress`, `audit`, `vm ...`)

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::io::Write as _;

const SHELL_CONFIG_PATH: &str = "/data/shell.json";
const MAX_OUTPUT_LINES: usize = 160;
const MAX_HISTORY: usize = 100;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct PersistedShellConfig {
    defs: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ShellExecResponse {
    pub ok: bool,
    pub command: String,
    pub expanded: String,
    pub value: Value,
    pub table: String,
    pub defs_count: usize,
    pub repl_active: bool,
    pub paste_active: bool,
}

#[derive(Clone, Debug)]
pub enum ShellBuiltin {
    Help,
    Clear,
    Defs,
    Def { name: String, body: String },
    Undef { name: String },
    History,
    Ps,
    Mem,
    Cpu,
    FsLs { path: String },
    FsCat { path: String },
    FsWrite { path: String, content: String },
    FsRm { path: String },
    Net,
    Rooms { set: Option<String> },
    Scale { pct: Option<u32> },
    Board,
    Tree,
    Apps,
    Audit,
    Egress,
    System,
    Hirsel { code: String },
    AppRun { name: String },
    AppSource { name: String },
    AppRollback { name: String },
    Js { code: String },
    Agent { goal: String },
    Vm { cmd: String },
    Acp { sub: String, arg: String },
    Ask { tier: String, prompt: String },
    Repl { line: Option<String> },
    Units,
    Unit { sub: String, name: String, rest: String },
    Which { name: String },
    Spawn { unit: String, args: String, target: String, floating: bool, workspace: Option<u64> },
    Instances,
    Send { id: String, event: String, value: String },
    MoveInstance { id: String, target: String },
    CloseInstance { id: String },
    Wm { args: Vec<String> },
    Devices { mode: String },
    Power { action: &'static str },
    Ssh { sub: String, rest: String },
    Echo { text: String },
    Unknown { name: String, args: Vec<String> },
}

pub struct ParsedShellLine {
    pub raw: String,
    pub expanded: String,
    pub builtin: ShellBuiltin,
    pub pipeline: Vec<String>,
}

#[derive(Clone, Debug)]
pub enum ShellOutputBlock {
    Text(String),
    Table {
        prompt: String,
        value: Value,
        force_json: bool,
        ok: bool,
    },
}

pub struct ShellState {
    pub defs: BTreeMap<String, String>,
    pub history: Vec<String>,
    pub history_cursor: Option<usize>,
    pub input: String,
    pub output_lines: Vec<String>,
    pub blocks: Vec<ShellOutputBlock>,
    pub current_cols: usize,
    pub last_command: String,
    pub last_value: Value,
    pub last_table: String,
    pub last_ok: bool,
    pub repl_active: bool,
    pub paste_active: bool,
    pub units_count: usize,
}

impl ShellState {
    pub fn load() -> Self {
        let defs = match std::fs::read_to_string(SHELL_CONFIG_PATH) {
            Ok(raw) => serde_json::from_str::<PersistedShellConfig>(&raw)
                .map(|c| c.defs)
                .unwrap_or_default(),
            Err(_) => {
                let mut d = BTreeMap::new();
                d.insert("top".to_string(), "ps | sort rss_mb desc | first 6".to_string());
                d.insert("heavy".to_string(), "ps | where rss_mb > 0 | sort rss_mb desc".to_string());
                d
            }
        };
        let mut st = Self {
            defs,
            history: Vec::new(),
            history_cursor: None,
            input: String::new(),
            output_lines: Vec::new(),
            blocks: Vec::new(),
            current_cols: 68,
            last_command: String::new(),
            last_value: json!(null),
            last_table: String::new(),
            last_ok: true,
            repl_active: false,
            paste_active: false,
            units_count: 0,
        };
        st.push_output("hirsel-sh 0.1 · structured OS shell (type `help`, `repl`, `units`, `ps`, `acp`)");
        st
    }

    pub fn persist(&self) {
        let cfg = PersistedShellConfig { defs: self.defs.clone() };
        if let Ok(json) = serde_json::to_string_pretty(&cfg) {
            if let Ok(mut f) = std::fs::File::create(SHELL_CONFIG_PATH) {
                let _ = f.write_all(json.as_bytes()).and_then(|_| f.sync_all());
            }
        }
    }

    pub fn push_output(&mut self, text: &str) {
        self.blocks.push(ShellOutputBlock::Text(text.to_string()));
        if self.blocks.len() > 64 {
            let drain = self.blocks.len() - 64;
            self.blocks.drain(..drain);
        }
        for line in text.lines() {
            self.output_lines.push(line.to_string());
        }
        if self.output_lines.len() > MAX_OUTPUT_LINES {
            let drain = self.output_lines.len() - MAX_OUTPUT_LINES;
            self.output_lines.drain(..drain);
        }
    }

    pub fn record_table_block(&mut self, prompt: &str, value: Value, force_json: bool, ok: bool) {
        let formatted = format_table_width(&value, force_json, self.current_cols);
        self.blocks.push(ShellOutputBlock::Table {
            prompt: prompt.to_string(),
            value,
            force_json,
            ok,
        });
        if self.blocks.len() > 64 {
            let drain = self.blocks.len() - 64;
            self.blocks.drain(..drain);
        }
        if !prompt.is_empty() {
            self.output_lines.push(prompt.to_string());
        }
        if !formatted.is_empty() {
            if ok {
                for line in formatted.lines() {
                    self.output_lines.push(line.to_string());
                }
            } else {
                for line in format!("err: {formatted}").lines() {
                    self.output_lines.push(line.to_string());
                }
            }
        }
        if self.output_lines.len() > MAX_OUTPUT_LINES {
            let drain = self.output_lines.len() - MAX_OUTPUT_LINES;
            self.output_lines.drain(..drain);
        }
    }

    /// Re-render all structured scrollback tables whenever the terminal pane width changes.
    pub fn reflow_for_cols(&mut self, cols: usize) {
        let cols = cols.clamp(32, 320);
        if cols == self.current_cols {
            return;
        }
        self.current_cols = cols;
        self.output_lines.clear();
        for blk in &self.blocks {
            match blk {
                ShellOutputBlock::Text(t) => {
                    for line in t.lines() {
                        self.output_lines.push(line.to_string());
                    }
                }
                ShellOutputBlock::Table { prompt, value, force_json, ok } => {
                    if !prompt.is_empty() {
                        self.output_lines.push(prompt.clone());
                    }
                    let formatted = format_table_width(value, *force_json, cols);
                    if !formatted.is_empty() {
                        if *ok {
                            for line in formatted.lines() {
                                self.output_lines.push(line.to_string());
                            }
                        } else {
                            for line in format!("err: {formatted}").lines() {
                                self.output_lines.push(line.to_string());
                            }
                        }
                    }
                }
            }
        }
        if self.output_lines.len() > MAX_OUTPUT_LINES {
            let drain = self.output_lines.len() - MAX_OUTPUT_LINES;
            self.output_lines.drain(..drain);
        }
    }

    pub fn record_history(&mut self, cmd: &str) {
        let trimmed = cmd.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.history.last().map(|s| s.as_str()) != Some(trimmed) {
            self.history.push(trimmed.to_string());
            if self.history.len() > MAX_HISTORY {
                self.history.remove(0);
            }
        }
        self.history_cursor = None;
    }

    pub fn history_up(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let next = match self.history_cursor {
            None => self.history.len() - 1,
            Some(0) => 0,
            Some(i) => i - 1,
        };
        self.history_cursor = Some(next);
        self.input = self.history[next].clone();
    }

    pub fn history_down(&mut self) {
        if self.history.is_empty() {
            return;
        }
        match self.history_cursor {
            None => {}
            Some(i) if i + 1 < self.history.len() => {
                self.history_cursor = Some(i + 1);
                self.input = self.history[i + 1].clone();
            }
            Some(_) => {
                self.history_cursor = None;
                self.input.clear();
            }
        }
    }

    pub fn clear_output(&mut self) {
        self.output_lines.clear();
        self.blocks.clear();
    }
}

pub fn split_pipeline(input: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escape = false;

    for ch in input.chars() {
        if escape {
            cur.push(ch);
            escape = false;
            continue;
        }
        if ch == '\\' && !in_single {
            cur.push(ch);
            escape = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            cur.push(ch);
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            cur.push(ch);
            continue;
        }
        if ch == '|' && !in_single && !in_double {
            let trimmed = cur.trim();
            if !trimmed.is_empty() {
                parts.push(trimmed.to_string());
            }
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    let trimmed = cur.trim();
    if !trimmed.is_empty() {
        parts.push(trimmed.to_string());
    }
    parts
}

pub fn tokenize(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escape = false;
    let mut had_token = false;

    for ch in input.chars() {
        if escape {
            cur.push(ch);
            escape = false;
            had_token = true;
            continue;
        }
        if ch == '\\' && !in_single {
            escape = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            had_token = true;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            had_token = true;
            continue;
        }
        if ch.is_whitespace() && !in_single && !in_double {
            if had_token || !cur.is_empty() {
                tokens.push(std::mem::take(&mut cur));
                had_token = false;
            }
        } else {
            cur.push(ch);
            had_token = true;
        }
    }
    if had_token || !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

pub fn expand_defs(raw: &str, defs: &BTreeMap<String, String>) -> String {
    let mut current = raw.trim().to_string();
    for _ in 0..8 {
        let trimmed = current.trim();
        // Never expand inside `def`, `undef`, `hirsel`, `eval`, `js`, `vm`
        if trimmed.starts_with("def ")
            || trimmed.starts_with("undef ")
            || trimmed.starts_with("hirsel ")
            || trimmed.starts_with("eval ")
            || trimmed.starts_with("js ")
            || trimmed.starts_with("vm ")
        {
            break;
        }
        let stages = split_pipeline(trimmed);
        let Some(first_stage) = stages.first() else {
            break;
        };
        let toks = tokenize(first_stage);
        let Some(head) = toks.first() else {
            break;
        };
        let Some(body) = defs.get(head) else {
            break;
        };
        // Replace first token with definition body, preserving extra args and trailing pipeline stages.
        let rest_args = first_stage
            .strip_prefix(head.as_str())
            .map(|s| s.trim())
            .unwrap_or("");
        let mut rebuilt = if rest_args.is_empty() {
            body.clone()
        } else {
            format!("{body} {rest_args}")
        };
        if stages.len() > 1 {
            rebuilt.push_str(" | ");
            rebuilt.push_str(&stages[1..].join(" | "));
        }
        if rebuilt == current {
            break;
        }
        current = rebuilt;
    }
    current
}

pub fn parse_line(raw: &str, defs: &BTreeMap<String, String>) -> ParsedShellLine {
    let trimmed = raw.trim();

    // Handle `def <name> = <pipeline>` BEFORE pipeline splitting so `|` belongs to the definition!
    if let Some(rest) = trimmed.strip_prefix("def ") {
        if let Some((lhs, rhs)) = rest.split_once('=') {
            let name = lhs.trim().to_string();
            let body = rhs.trim().to_string();
            return ParsedShellLine {
                raw: trimmed.to_string(),
                expanded: trimmed.to_string(),
                builtin: ShellBuiltin::Def { name, body },
                pipeline: Vec::new(),
            };
        }
    }

    // Handle `hirsel ...`, `eval ...`, `js ...`, `vm ...` directly so pipes/operators inside them aren't stolen
    if let Some(code) = trimmed.strip_prefix("hirsel ").or_else(|| trimmed.strip_prefix("eval ")) {
        return ParsedShellLine {
            raw: trimmed.to_string(),
            expanded: trimmed.to_string(),
            builtin: ShellBuiltin::Hirsel { code: code.trim().to_string() },
            pipeline: Vec::new(),
        };
    }
    if let Some(code) = trimmed.strip_prefix("js ") {
        return ParsedShellLine {
            raw: trimmed.to_string(),
            expanded: trimmed.to_string(),
            builtin: ShellBuiltin::Js { code: code.trim().to_string() },
            pipeline: Vec::new(),
        };
    }
    if let Some(cmd) = trimmed.strip_prefix("vm ") {
        return ParsedShellLine {
            raw: trimmed.to_string(),
            expanded: trimmed.to_string(),
            builtin: ShellBuiltin::Vm { cmd: cmd.trim().to_string() },
            pipeline: Vec::new(),
        };
    }
    if let Some(rest) = trimmed.strip_prefix("unit compile ").or_else(|| trimmed.strip_prefix("unit build ")) {
        let mut sp = rest.trim().splitn(2, char::is_whitespace);
        let name = sp.next().unwrap_or("").trim().to_string();
        let code = sp.next().unwrap_or("").trim().to_string();
        return ParsedShellLine {
            raw: trimmed.to_string(),
            expanded: trimmed.to_string(),
            builtin: ShellBuiltin::Unit { sub: "compile".to_string(), name, rest: code },
            pipeline: Vec::new(),
        };
    }
    if trimmed == ":paste" || trimmed.starts_with(":paste ") {
        return ParsedShellLine {
            raw: trimmed.to_string(),
            expanded: trimmed.to_string(),
            builtin: ShellBuiltin::Repl { line: Some(trimmed.to_string()) },
            pipeline: Vec::new(),
        };
    }
    if let Some(rest) = trimmed.strip_prefix("repl ") {
        return ParsedShellLine {
            raw: trimmed.to_string(),
            expanded: trimmed.to_string(),
            builtin: ShellBuiltin::Repl { line: Some(rest.trim().to_string()) },
            pipeline: Vec::new(),
        };
    }
    if let Some(rest) = trimmed.strip_prefix("ssh key add ").or_else(|| trimmed.strip_prefix("ssh passwd ")) {
        let sub = if trimmed.starts_with("ssh key add ") { "key_add" } else { "passwd" };
        return ParsedShellLine {
            raw: trimmed.to_string(),
            expanded: trimmed.to_string(),
            builtin: ShellBuiltin::Ssh { sub: sub.to_string(), rest: rest.trim().to_string() },
            pipeline: Vec::new(),
        };
    }

    let expanded = expand_defs(trimmed, defs);
    let stages = split_pipeline(&expanded);
    let first = stages.first().cloned().unwrap_or_default();
    let pipeline = if stages.len() > 1 { stages[1..].to_vec() } else { Vec::new() };
    let toks = tokenize(&first);
    let cmd = toks.first().map(|s| s.as_str()).unwrap_or("");

    let builtin = match cmd {
        "" | "help" | "?" => ShellBuiltin::Help,
        "clear" | "cls" => ShellBuiltin::Clear,
        "defs" | "aliases" => ShellBuiltin::Defs,
        "undef" => ShellBuiltin::Undef {
            name: toks.get(1).cloned().unwrap_or_default(),
        },
        "history" => ShellBuiltin::History,
        "ps" | "procs" | "tasks" => ShellBuiltin::Ps,
        "mem" | "memory" | "free" => ShellBuiltin::Mem,
        "cpu" | "cpus" => ShellBuiltin::Cpu,
        "fs" => {
            let sub = toks.get(1).map(|s| s.as_str()).unwrap_or("ls");
            match sub {
                "cat" | "read" => ShellBuiltin::FsCat {
                    path: toks.get(2).cloned().unwrap_or_else(|| "/data".to_string()),
                },
                "write" => {
                    let path = toks.get(2).cloned().unwrap_or_default();
                    let content = if toks.len() > 3 {
                        toks[3..].join(" ")
                    } else {
                        String::new()
                    };
                    ShellBuiltin::FsWrite { path, content }
                }
                "rm" | "del" => ShellBuiltin::FsRm {
                    path: toks.get(2).cloned().unwrap_or_default(),
                },
                _ => ShellBuiltin::FsLs {
                    path: toks.get(2).cloned().unwrap_or_else(|| "/data".to_string()),
                },
            }
        }
        "ls" => ShellBuiltin::FsLs {
            path: toks.get(1).cloned().unwrap_or_else(|| "/data".to_string()),
        },
        "cat" => ShellBuiltin::FsCat {
            path: toks.get(1).cloned().unwrap_or_default(),
        },
        "net" | "network" => ShellBuiltin::Net,
        "rooms" | "room" | "theme" => ShellBuiltin::Rooms {
            set: toks.get(1).cloned(),
        },
        "scale" => ShellBuiltin::Scale {
            pct: toks.get(1).and_then(|s| s.trim_end_matches('%').parse::<u32>().ok()),
        },
        "board" | "cards" => ShellBuiltin::Board,
        "tree" => ShellBuiltin::Tree,
        "apps" | "windows" => ShellBuiltin::Apps,
        "run" => ShellBuiltin::AppRun {
            name: toks.get(1).cloned().unwrap_or_default(),
        },
        "source" | "src" => ShellBuiltin::AppSource {
            name: toks.get(1).cloned().unwrap_or_else(|| "activity".to_string()),
        },
        "rollback" => ShellBuiltin::AppRollback {
            name: toks.get(1).cloned().unwrap_or_default(),
        },
        "audit" => ShellBuiltin::Audit,
        "egress" => ShellBuiltin::Egress,
        "sys" | "system" | "uname" => ShellBuiltin::System,
        "agent" => ShellBuiltin::Agent {
            goal: if toks.len() > 1 {
                toks[1..].join(" ")
            } else {
                "Audit Hirsel-OS workstation".to_string()
            },
        },
        "acp" => {
            let sub = toks.get(1).cloned().unwrap_or_else(|| "providers".to_string());
            let arg = if toks.len() > 2 { toks[2..].join(" ") } else { String::new() };
            ShellBuiltin::Acp { sub, arg }
        }
        "ask" => {
            if toks.get(1).map(|s| s.as_str()) == Some("--tier") && toks.len() >= 4 {
                ShellBuiltin::Ask {
                    tier: toks[2].clone(),
                    prompt: toks[3..].join(" "),
                }
            } else {
                ShellBuiltin::Ask {
                    tier: "balanced".to_string(),
                    prompt: if toks.len() > 1 { toks[1..].join(" ") } else { String::new() },
                }
            }
        }
        "repl" | "hirsel-repl" => ShellBuiltin::Repl { line: None },
        "units" => ShellBuiltin::Units,
        "unit" => {
            let sub = toks.get(1).cloned().unwrap_or_else(|| "list".to_string());
            let name = toks.get(2).cloned().unwrap_or_default();
            let rest = if toks.len() > 3 { toks[3..].join(" ") } else { String::new() };
            ShellBuiltin::Unit { sub, name, rest }
        }
        "which" | "type" => ShellBuiltin::Which {
            name: toks.get(1).cloned().unwrap_or_default(),
        },
        "spawn" | "open" => {
            let unit = toks.get(1).cloned().unwrap_or_default();
            let mut target = "flatland".to_string();
            let mut floating = false;
            let mut workspace: Option<u64> = None;
            let mut arg_parts: Vec<String> = Vec::new();
            let mut i = 2usize;
            while i < toks.len() {
                if toks[i] == "--in" || toks[i] == "--renderer" || toks[i] == "-t" {
                    if let Some(t) = toks.get(i + 1) {
                        target = t.clone();
                        i += 2;
                        continue;
                    }
                } else if toks[i] == "--float" || toks[i] == "--floating" {
                    floating = true;
                    i += 1;
                    continue;
                } else if toks[i] == "--ws" || toks[i] == "--workspace" {
                    if let Some(w) = toks.get(i + 1).and_then(|s| s.parse::<u64>().ok()) {
                        workspace = Some(w);
                        i += 2;
                        continue;
                    }
                }
                arg_parts.push(toks[i].clone());
                i += 1;
            }
            ShellBuiltin::Spawn {
                unit,
                args: arg_parts.join(" "),
                target,
                floating,
                workspace,
            }
        }
        "instances" | "inst" | "panes" => ShellBuiltin::Instances,
        "send" => {
            let id = toks.get(1).cloned().unwrap_or_default();
            let event = toks.get(2).cloned().unwrap_or_default();
            let value = if toks.len() > 3 { toks[3..].join(" ") } else { String::new() };
            ShellBuiltin::Send { id, event, value }
        }
        "move" => {
            let id = toks.get(1).cloned().unwrap_or_default();
            let target = toks.get(2).cloned().unwrap_or_default();
            ShellBuiltin::MoveInstance { id, target }
        }
        "close" => ShellBuiltin::CloseInstance {
            id: toks.get(1).cloned().unwrap_or_default(),
        },
        "wm" => ShellBuiltin::Wm {
            args: if toks.len() > 1 { toks[1..].to_vec() } else { Vec::new() },
        },
        "devices" | "devtree" | "hw" => ShellBuiltin::Devices {
            mode: toks.get(1).cloned().unwrap_or_else(|| "all".to_string()),
        },
        "lspci" => ShellBuiltin::Devices { mode: "pci".to_string() },
        "lsusb" => ShellBuiltin::Devices { mode: "usb".to_string() },
        "shutdown" | "poweroff" => ShellBuiltin::Power { action: "poweroff" },
        "reboot" | "restart" => ShellBuiltin::Power { action: "reboot" },
        "ssh" => {
            let sub = toks.get(1).cloned().unwrap_or_else(|| "status".to_string());
            let rest = if toks.len() > 2 { toks[2..].join(" ") } else { String::new() };
            ShellBuiltin::Ssh { sub, rest }
        }
        "echo" => ShellBuiltin::Echo {
            text: if toks.len() > 1 { toks[1..].join(" ") } else { String::new() },
        },
        other => ShellBuiltin::Unknown {
            name: other.to_string(),
            args: if toks.len() > 1 { toks[1..].to_vec() } else { Vec::new() },
        },
    };

    ParsedShellLine {
        raw: trimmed.to_string(),
        expanded,
        builtin,
        pipeline,
    }
}

fn val_as_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.parse::<f64>().ok(),
        _ => None,
    }
}

fn val_as_str(v: &Value) -> String {
    match v {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else if let Some(f) = n.as_f64() {
                format!("{f:.2}").trim_end_matches('0').trim_end_matches('.').to_string()
            } else {
                n.to_string()
            }
        }
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn cmp_values(field_val: &Value, op: &str, rhs_str: &str) -> bool {
    let lhs_num = val_as_f64(field_val);
    let rhs_num = rhs_str.parse::<f64>().ok();
    match op {
        "==" | "=" => {
            if let (Some(a), Some(b)) = (lhs_num, rhs_num) {
                (a - b).abs() < 1e-9
            } else {
                val_as_str(field_val).eq_ignore_ascii_case(rhs_str)
            }
        }
        "!=" => {
            if let (Some(a), Some(b)) = (lhs_num, rhs_num) {
                (a - b).abs() >= 1e-9
            } else {
                !val_as_str(field_val).eq_ignore_ascii_case(rhs_str)
            }
        }
        ">" => match (lhs_num, rhs_num) {
            (Some(a), Some(b)) => a > b,
            _ => val_as_str(field_val).as_str() > rhs_str,
        },
        ">=" => match (lhs_num, rhs_num) {
            (Some(a), Some(b)) => a >= b,
            _ => val_as_str(field_val).as_str() >= rhs_str,
        },
        "<" => match (lhs_num, rhs_num) {
            (Some(a), Some(b)) => a < b,
            _ => val_as_str(field_val).as_str() < rhs_str,
        },
        "<=" => match (lhs_num, rhs_num) {
            (Some(a), Some(b)) => a <= b,
            _ => val_as_str(field_val).as_str() <= rhs_str,
        },
        "contains" | "~=" => val_as_str(field_val)
            .to_ascii_lowercase()
            .contains(&rhs_str.to_ascii_lowercase()),
        _ => false,
    }
}

pub fn apply_pipeline(mut val: Value, stages: &[String]) -> Result<(Value, bool), String> {
    let mut force_json = false;
    for stage in stages {
        let toks = tokenize(stage);
        let Some(op) = toks.first().map(|s| s.as_str()) else {
            continue;
        };
        match op {
            "where" => {
                if toks.len() < 4 {
                    return Err("usage: | where <field> <==|!=|>|>=|<|<=|contains> <value>".to_string());
                }
                let field = &toks[1];
                let cmp = toks[2].as_str();
                let rhs = toks[3..].join(" ");
                let items = match val {
                    Value::Array(arr) => arr,
                    other => vec![other],
                };
                let filtered: Vec<Value> = items
                    .into_iter()
                    .filter(|item| {
                        item.get(field)
                            .map(|fv| cmp_values(fv, cmp, &rhs))
                            .unwrap_or(false)
                    })
                    .collect();
                val = Value::Array(filtered);
            }
            "sort" | "sort-by" => {
                let Some(field) = toks.get(1) else {
                    return Err("usage: | sort <field> [asc|desc]".to_string());
                };
                let desc = toks
                    .get(2)
                    .map(|s| s.eq_ignore_ascii_case("desc") || s == "-r")
                    .unwrap_or(false);
                if let Value::Array(mut arr) = val {
                    arr.sort_by(|a, b| {
                        let fa = a.get(field);
                        let fb = b.get(field);
                        let ord = match (fa.and_then(val_as_f64), fb.and_then(val_as_f64)) {
                            (Some(na), Some(nb)) => {
                                na.partial_cmp(&nb).unwrap_or(std::cmp::Ordering::Equal)
                            }
                            _ => {
                                let sa = fa.map(val_as_str).unwrap_or_default();
                                let sb = fb.map(val_as_str).unwrap_or_default();
                                sa.cmp(&sb)
                            }
                        };
                        if desc { ord.reverse() } else { ord }
                    });
                    val = Value::Array(arr);
                }
            }
            "select" => {
                if toks.len() < 2 {
                    return Err("usage: | select <col1,col2,...>".to_string());
                }
                let fields: Vec<String> = toks[1..]
                    .iter()
                    .flat_map(|t| t.split(','))
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                let project = |item: Value| -> Value {
                    let mut out = Map::new();
                    for f in &fields {
                        out.insert(f.clone(), item.get(f).cloned().unwrap_or(Value::Null));
                    }
                    Value::Object(out)
                };
                val = match val {
                    Value::Array(arr) => Value::Array(arr.into_iter().map(project).collect()),
                    other => project(other),
                };
            }
            "first" | "head" => {
                let n = toks.get(1).and_then(|s| s.parse::<usize>().ok()).unwrap_or(5);
                if let Value::Array(arr) = val {
                    val = Value::Array(arr.into_iter().take(n).collect());
                }
            }
            "last" | "tail" => {
                let n = toks.get(1).and_then(|s| s.parse::<usize>().ok()).unwrap_or(5);
                if let Value::Array(arr) = val {
                    let start = arr.len().saturating_sub(n);
                    val = Value::Array(arr.into_iter().skip(start).collect());
                }
            }
            "count" => {
                let count = match &val {
                    Value::Array(a) => a.len(),
                    Value::Object(m) => m.len(),
                    Value::Null => 0,
                    _ => 1,
                };
                val = json!({ "count": count });
            }
            "get" => {
                let Some(field) = toks.get(1) else {
                    return Err("usage: | get <field>".to_string());
                };
                val = match val {
                    Value::Array(arr) => Value::Array(
                        arr.into_iter()
                            .map(|item| item.get(field).cloned().unwrap_or(Value::Null))
                            .collect(),
                    ),
                    other => other.get(field).cloned().unwrap_or(Value::Null),
                };
            }
            "json" => {
                force_json = true;
            }
            other => {
                return Err(format!("unknown pipeline stage `{other}` (try: where, sort, select, first, last, count, get, json)"));
            }
        }
    }
    Ok((val, force_json))
}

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

pub fn is_shell_builtin_name(name: &str) -> bool {
    matches!(
        name,
        "help" | "?" | "clear" | "cls" | "defs" | "aliases" | "def" | "undef" | "history"
            | "ps" | "procs" | "tasks" | "mem" | "memory" | "free" | "cpu" | "cpus"
            | "fs" | "ls" | "cat" | "net" | "network" | "rooms" | "room" | "theme"
            | "scale" | "board" | "cards" | "tree" | "apps" | "windows" | "run"
            | "source" | "src" | "rollback" | "audit" | "egress" | "sys" | "system" | "uname"
            | "hirsel" | "eval" | "js" | "agent" | "vm" | "acp" | "ask"
            | "repl" | "hirsel-repl" | "units" | "unit" | "which" | "type"
            | "spawn" | "open" | "instances" | "inst" | "panes" | "send" | "move" | "close"
            | "wm" | "devices" | "devtree" | "hw" | "lspci" | "lsusb" | "shutdown" | "poweroff"
            | "reboot" | "restart" | "ssh" | "echo"
    )
}

pub fn help_value() -> Value {
    json!([
        {"cmd": "spawn <unit> [args] [--in flatland|figments]", "desc": "Spawn a live ui@1 instance (counter, mon, browser, activity, ...)"},
        {"cmd": "instances | send <id> <ev> [val] | move <id> <target> | close <id>", "desc": "Inspect, control, move between renderers, or close live instances"},
        {"cmd": "wm | source wm | :paste wm", "desc": "Inspect or hot-swap the live Hirsel Window Manager (with invariant guard)"},
        {"cmd": "which <name>", "desc": "Show exact provenance (alias, builtin, or /data/units/<name>.hirsel) & shadowing"},
        {"cmd": "ps | mem | cpu", "desc": "Real Zircon processes, kernel RAM, per-CPU load"},
        {"cmd": "lspci | lsusb | devices [all|pci|usb|unbound|dump]", "desc": "Inspect live PCI/USB/ACPI device tree, unbound hardware & dump /data/hw-report.json"},
        {"cmd": "shutdown | reboot", "desc": "Gracefully power off or restart Hirsel-OS via fuchsia.hardware.power.statecontrol/Admin"},
        {"cmd": "fs ls|cat|write|rm <path>", "desc": "Inspect or edit Fxfs /data files"},
        {"cmd": "tree | apps | board", "desc": "Inspect live OS visual tree, live apps, Figments board"},
        {"cmd": "hirsel <code> | eval <code>", "desc": "Compile & run real Hirsel against typed os@1 + ui@1 libraries"},
        {"cmd": "repl | :paste [unit] | units | unit <sub...>", "desc": "Interactive Hirsel REPL & 0ms runnable shell units"},
        {"cmd": "ssh [status|key|passwd]", "desc": "Native SSH-2.0 server (:2222) & Ed25519 authorized_keys"},
        {"cmd": "source <name> | run <name> | rollback <name>", "desc": "Inspect, execute, or roll back live Hirsel app/unit code"},
        {"cmd": "def <name> = <pipeline> | undef <name> | defs", "desc": "Define, remove, or list persistent shell aliases"},
        {"cmd": "rooms [name] | scale [pct]", "desc": "Inspect or switch OS room theme / UI scale"},
        {"cmd": "net | egress | audit | sys", "desc": "Network, FIDL egress_gw, audit log, OS info"},
        {"cmd": "js <code> | agent <goal> | vm <cmd>", "desc": "Eval in hirsel-js@1, run hirsel-agent, or x64 Linux vm-dev"},
        {"cmd": "| where|sort|select|first|count|json", "desc": "Structured pipeline operators"}
    ])
}

/// Safe Fxfs path restriction for `fs` builtins (allows reading `/data` and `/pkg`, writing only `/data`).
pub fn sanitize_fs_path(path: &str, write: bool) -> Result<String, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Ok("/data".to_string());
    }
    if trimmed.contains("..") {
        return Err("path traversal `..` is not allowed".to_string());
    }
    if write {
        if !trimmed.starts_with("/data/") {
            return Err("writes are restricted to /data/<file>".to_string());
        }
    } else if !(trimmed == "/data"
        || trimmed.starts_with("/data/")
        || trimmed == "/pkg"
        || trimmed.starts_with("/pkg/")
        || trimmed == "/tmp"
        || trimmed.starts_with("/tmp/"))
    {
        return Err("reads are restricted to /data, /tmp, or /pkg".to_string());
    }
    Ok(trimmed.to_string())
}
