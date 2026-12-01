use super::{ParsedShellLine, ShellBuiltin};
use serde_json::{Value, json};
use std::collections::BTreeMap;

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
