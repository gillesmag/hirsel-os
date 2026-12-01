mod compiler;
mod runtime;

use compiler::*;
use runtime::*;
// hirsel-eval: OS-resident Native Hirsel Compiler, Type-Checker, Dynamic Pack Host, and Runner.
//
// Runs inside an isolated zero-ambient Zircon Job spawned by `hirsel_shell`.
// Preloads Hirsel's `core` + Hirsel-OS's `os` and `ui` libraries ONCE at startup, caches their
// checked declarations & lowered CoreIR bodies, compiles user Units & scripts directly with
// Cranelift into `.hirsel-mod` native machine code, installs them into a Zircon dual-mapped
// W^X RX VMO code slab (`hirsel-code` + `hirsel-pack`), and executes them natively via
// `PlaceSlot` atomic hot-reload and `ContainedWorker`!

use hirsel_core_rt::run_stop::ContainedWorker;
use hirsel_mod::Mask;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::time::Instant;

include!(concat!(env!("OUT_DIR"), "/embedded_libs.rs"));

#[derive(Deserialize)]
struct EvalRequest {
    #[serde(default = "default_op")]
    pub(crate) op: String,
    #[serde(default)]
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) source: String,
    #[serde(default)]
    pub(crate) stdin: String,
    #[serde(default = "default_limit")]
    pub(crate) limit_bytes: u64,
}

fn default_op() -> String {
    "eval".to_string()
}

fn default_limit() -> u64 {
    16 * 1024 * 1024
}

#[derive(Serialize)]
pub(crate) struct EvalResponse {
    pub(crate) ok: bool,
    pub(crate) diagnostics: Vec<String>,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) logs: Vec<String>,
    pub(crate) ops: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) json_out: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) ui_tree: Option<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) state_updates: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) unit_meta: Option<Value>,
    pub(crate) used_bytes: u64,
    pub(crate) compile_ms: u64,
    pub(crate) run_ms: u64,
}

impl EvalResponse {
    pub(crate) fn err(diagnostics: Vec<String>, compile_ms: u64) -> Self {
        Self {
            ok: false,
            diagnostics,
            stdout: String::new(),
            stderr: String::new(),
            logs: Vec::new(),
            ops: Vec::new(),
            json_out: None,
            ui_tree: None,
            state_updates: Vec::new(),
            unit_meta: None,
            used_bytes: 0,
            compile_ms,
            run_ms: 0,
        }
    }
}


fn handle_request(
    base: &CachedBase,
    pack: &mut PackRuntime<'_>,
    units: &mut HashMap<String, CompiledUnit>,
    req: &EvalRequest,
) -> EvalResponse {
    match req.op.as_str() {
        "check" => match compile_to_joined(base, &req.source, true) {
            Ok((_, compile_ms)) => EvalResponse {
                ok: true,
                diagnostics: Vec::new(),
                stdout: String::new(),
                stderr: String::new(),
                logs: vec!["check OK".to_string()],
                ops: Vec::new(),
                json_out: None,
                ui_tree: None,
                state_updates: Vec::new(),
                unit_meta: None,
                used_bytes: 0,
                compile_ms,
                run_ms: 0,
            },
            Err((diags, compile_ms)) => EvalResponse::err(diags, compile_ms),
        },
        "compile_unit" => {
            let name = req.name.trim().to_string();
            if name.is_empty()
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            {
                return EvalResponse::err(
                    vec!["invalid unit name (use [a-zA-Z0-9_-])".to_string()],
                    0,
                );
            }
            let t_total = Instant::now();
            match compile_to_joined(base, &req.source, false) {
                Ok((Some((joined, entry_fn, functions_count)), _)) => {
                    let prev = units.remove(&name);
                    let prev_rev = prev.as_ref().map(|u| u.rev).unwrap_or(0);
                    let existing_slot = prev.and_then(|u| match u.backend {
                        UnitBackend::Native { slot, place, .. } => {
                            let ver = place.version();
                            drop(place);
                            Some((slot, ver))
                        }
                        UnitBackend::Interpreted { .. } => None,
                    });
                    let backend = if is_pure_str_unit(&joined, entry_fn) {
                        match install_native_place(pack, &joined, entry_fn, &name, existing_slot) {
                            Ok((slot, place, mod_bytes)) => {
                                pack.loader_worker.park();
                                let _ = pack.loader.reclaim();
                                UnitBackend::Native {
                                    slot,
                                    place,
                                    mod_bytes,
                                }
                            }
                            Err(e) => {
                                return EvalResponse::err(
                                    vec![e],
                                    t_total.elapsed().as_millis() as u64,
                                );
                            }
                        }
                    } else {
                        UnitBackend::Interpreted { joined, entry_fn }
                    };
                    let compile_ms = t_total.elapsed().as_millis() as u64;
                    let mod_note = match &backend {
                        UnitBackend::Native { mod_bytes, .. } => {
                            format!("native .hirsel-mod {mod_bytes}B")
                        }
                        UnitBackend::Interpreted { .. } => "CoreIR".to_string(),
                    };
                    let unit = CompiledUnit {
                        name: name.clone(),
                        backend,
                        functions_count,
                        compile_ms,
                        rev: prev_rev + 1,
                        runs: 0,
                    };
                    let meta = unit.meta_json();
                    units.insert(name.clone(), unit);
                    EvalResponse {
                        ok: true,
                        diagnostics: Vec::new(),
                        stdout: String::new(),
                        stderr: String::new(),
                        logs: vec![format!(
                            "compiled runnable unit `{name}` (rev {}, {functions_count} fns, {mod_note}, {compile_ms}ms)",
                            prev_rev + 1
                        )],
                        ops: Vec::new(),
                        json_out: None,
                        ui_tree: None,
                        state_updates: Vec::new(),
                        unit_meta: Some(meta),
                        used_bytes: 0,
                        compile_ms,
                        run_ms: 0,
                    }
                }
                Ok((None, compile_ms)) => {
                    EvalResponse::err(vec!["internal: no joined unit".into()], compile_ms)
                }
                Err((diags, compile_ms)) => EvalResponse::err(diags, compile_ms),
            }
        }
        "run_unit" => {
            let name = req.name.trim();
            let Some(unit) = units.get_mut(name) else {
                return EvalResponse::err(vec![format!("compiled unit `{name}` not found")], 0);
            };
            unit.runs += 1;
            let meta = unit.meta_json();
            match &unit.backend {
                UnitBackend::Native { place, .. } => {
                    execute_native_place(pack, place, &req.stdin, req.limit_bytes, 0, Some(meta))
                }
                UnitBackend::Interpreted { joined, entry_fn } => {
                    execute_interpreted(joined, *entry_fn, &req.stdin, req.limit_bytes, 0, Some(meta))
                }
            }
        }
        "list_units" => {
            let mut list: Vec<Value> = units.values().map(CompiledUnit::meta_json).collect();
            list.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
            EvalResponse {
                ok: true,
                diagnostics: Vec::new(),
                stdout: String::new(),
                stderr: String::new(),
                logs: Vec::new(),
                ops: Vec::new(),
                json_out: Some(Value::Array(list)),
                ui_tree: None,
                state_updates: Vec::new(),
                unit_meta: None,
                used_bytes: 0,
                compile_ms: 0,
                run_ms: 0,
            }
        }
        "drop_unit" => {
            let removed = units.remove(req.name.trim()).is_some();
            if removed {
                pack.loader_worker.park();
                let _ = pack.loader.reclaim();
            }
            EvalResponse {
                ok: removed,
                diagnostics: if removed {
                    Vec::new()
                } else {
                    vec![format!("unit `{}` not loaded", req.name.trim())]
                },
                stdout: String::new(),
                stderr: String::new(),
                logs: Vec::new(),
                ops: Vec::new(),
                json_out: None,
                ui_tree: None,
                state_updates: Vec::new(),
                unit_meta: None,
                used_bytes: 0,
                compile_ms: 0,
                run_ms: 0,
            }
        }
        _ => {
            let t_total = Instant::now();
            match compile_to_joined(base, &req.source, false) {
                Ok((Some((joined, entry_fn, _)), _)) => {
                    if is_pure_str_unit(&joined, entry_fn) {
                        match install_native_place(pack, &joined, entry_fn, "oneshot", None) {
                            Ok((_slot, place, _)) => {
                                let compile_ms = t_total.elapsed().as_millis() as u64;
                                let resp = execute_native_place(
                                    pack,
                                    &place,
                                    &req.stdin,
                                    req.limit_bytes,
                                    compile_ms,
                                    None,
                                );
                                drop(place);
                                pack.loader_worker.park();
                                let _ = pack.loader.reclaim();
                                resp
                            }
                            Err(e) => EvalResponse::err(
                                vec![e],
                                t_total.elapsed().as_millis() as u64,
                            ),
                        }
                    } else {
                        let compile_ms = t_total.elapsed().as_millis() as u64;
                        execute_interpreted(
                            &joined,
                            entry_fn,
                            &req.stdin,
                            req.limit_bytes,
                            compile_ms,
                            None,
                        )
                    }
                }
                Ok((None, compile_ms)) => {
                    EvalResponse::err(vec!["internal: no joined unit".into()], compile_ms)
                }
                Err((diags, compile_ms)) => EvalResponse::err(diags, compile_ms),
            }
        }
    }
}

fn resolve_dir(arg_flag: &str, default_pkg: &str, fallback_local: &str) -> PathBuf {
    let args: Vec<String> = std::env::args().collect();
    for i in 0..args.len() {
        if args[i] == arg_flag {
            if let Some(p) = args.get(i + 1) {
                return PathBuf::from(p);
            }
        }
    }
    let pkg = PathBuf::from(default_pkg);
    if pkg.exists() {
        return pkg;
    }
    PathBuf::from(fallback_local)
}

fn main() {
    let os_file = resolve_dir(
        "--os",
        "/pkg/data/hirsel/os/os.hirsel",
        "/workspace/hirsel-os/hirsel-os-lib/os.hirsel",
    );

    let base = match load_base(&os_file) {
        Ok(b) => b,
        Err(e) => {
            let err = json!({ "ready": false, "error": e });
            println!("{err}");
            let _ = io::stdout().flush();
            std::process::exit(1);
        }
    };

    let loader = match hirsel_pack::start(hirsel_pack::config(
        0,
        Mask::PURE,
        64 << 20,
        32 << 20,
        16 << 20,
    )) {
        Ok(l) => l,
        Err(e) => {
            let err = json!({ "ready": false, "error": format!("hirsel_pack::start failed: {e:?}") });
            println!("{err}");
            let _ = io::stdout().flush();
            std::process::exit(1);
        }
    };

    let scope_res = ContainedWorker::scope(|worker| {
        let mut pack = PackRuntime {
            loader,
            loader_worker: loader.worker(),
            worker,
            compile_seq: 0,
        };

        let banner = json!({
            "ready": true,
            "engine": "hirsel-pack-cranelift",
            "target": current_target().triple(),
            "arch": std::env::consts::ARCH,
            "core_modules": base.core_modules,
            "os_modules": base.os_modules,
            "cached_defs": base.base_defs.len(),
            "dynamic_units": true,
            "native_loader": true,
        });
        println!("{banner}");
        let _ = io::stdout().flush();

        let mut units: HashMap<String, CompiledUnit> = HashMap::new();
        let stdin = io::stdin();
        let mut stdout = io::stdout();
        for line_res in stdin.lock().lines() {
            let Ok(line) = line_res else { break };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let resp = match serde_json::from_str::<EvalRequest>(trimmed) {
                Ok(req) => handle_request(&base, &mut pack, &mut units, &req),
                Err(e) => EvalResponse::err(vec![format!("invalid request JSON: {e}")], 0),
            };
            if let Ok(json_line) = serde_json::to_string(&resp) {
                let _ = writeln!(stdout, "{json_line}");
                let _ = stdout.flush();
            }
        }
        pack.loader_worker.park();
        hirsel_core_rt::code::worker_park();
    });
    if let Err(e) = scope_res {
        let err = json!({ "ready": false, "error": format!("ContainedWorker::scope failed: {e:?}") });
        println!("{err}");
        let _ = io::stdout().flush();
        std::process::exit(1);
    }
}
