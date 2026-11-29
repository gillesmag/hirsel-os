// hirsel-eval: OS-resident Hirsel Compiler, Type-Checker, Dynamic Unit Registry, and Evaluator.
//
// Runs inside an isolated zero-ambient Zircon Job spawned by `hirsel_shell`.
// Preloads Hirsel's `core` + Hirsel-OS's `os` library ONCE at startup, caches their
// checked declarations & lowered CoreIR bodies, and serves line-delimited JSON requests:
//   - `check`        : type-check & ownership-check Hirsel code
//   - `eval`         : compile + materialize + execute one-shot Hirsel code
//   - `compile_unit` : dynamically compile Hirsel code into a materialized runnable CoreIR `Unit`
//                      cached in memory under `name` for 0ms-compile repeated execution!
//   - `run_unit`     : execute a previously compiled runnable `Unit` with fresh OS stdin/args
//   - `list_units`   : list all dynamically compiled runnable units in memory
//   - `drop_unit`    : unload a compiled unit by name

use hirsel_core_eval::Outcome;
use hirsel_core_front::{CoreCheck, Emitter, GenericTemplate, ModuleInput, Program};
use hirsel_core_ids::{DefPath, PackageId};
use hirsel_core_ir::{FuncId, Identity, Module};
use hirsel_core_layout::Target;
use hirsel_core_materialize::{Published, Resolver, Unit};
use hirsel_core_resolve::{
    Corpus, CorpusManifest, CorpusSource, ModulePath, ModuleSource, NameIndex, PackageManifest,
    Resolution, ResolutionScratch, SourceId,
};
use hirsel_core_syntax::SyntaxFile;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

include!(concat!(env!("OUT_DIR"), "/embedded_libs.rs"));

#[derive(Deserialize)]
struct EvalRequest {
    #[serde(default = "default_op")]
    op: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    source: String,
    #[serde(default)]
    stdin: String,
    #[serde(default = "default_limit")]
    limit_bytes: u64,
}

fn default_op() -> String {
    "eval".to_string()
}

fn default_limit() -> u64 {
    16 * 1024 * 1024
}

#[derive(Serialize)]
struct EvalResponse {
    ok: bool,
    diagnostics: Vec<String>,
    stdout: String,
    stderr: String,
    logs: Vec<String>,
    ops: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    json_out: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ui_tree: Option<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    state_updates: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    unit_meta: Option<Value>,
    used_bytes: u64,
    compile_ms: u64,
    run_ms: u64,
}

impl EvalResponse {
    fn err(diagnostics: Vec<String>, compile_ms: u64) -> Self {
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

struct LoweredDef {
    module: Module,
    function: FuncId,
    template: Option<GenericTemplate>,
}

struct CachedBase {
    manifest: CorpusManifest,
    sources: Vec<CorpusSource>,
    base_defs: HashMap<DefPath, LoweredDef>,
    core_modules: usize,
    os_modules: usize,
}

struct CompiledUnit {
    name: String,
    joined: Module,
    entry_fn: FuncId,
    functions_count: usize,
    compile_ms: u64,
    rev: u64,
    runs: u64,
}

impl CompiledUnit {
    fn meta_json(&self) -> Value {
        json!({
            "name": self.name,
            "rev": self.rev,
            "functions": self.functions_count,
            "compile_ms": self.compile_ms,
            "runs": self.runs,
            "engine": "hirsel-core-ir-unit",
        })
    }
}

fn current_target() -> Target {
    #[cfg(target_arch = "aarch64")]
    {
        Target::Aarch64Linux
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        Target::X86_64Linux
    }
}

fn pkg_id(name: &str) -> PackageId {
    PackageId {
        name: name.into(),
        version: "1".into(),
    }
}

fn load_base(os_file: &Path) -> Result<CachedBase, String> {
    let core_pkg = pkg_id("core");
    let os_pkg = pkg_id("os");
    let ui_pkg = pkg_id("ui");

    let mut core_sources_meta = Vec::with_capacity(EMBEDDED_CORE.len());
    let mut corpus_sources = Vec::with_capacity(EMBEDDED_CORE.len() + 2);

    for (stem, text) in EMBEDDED_CORE {
        let msrc = ModuleSource {
            foreign: None,
            captured: None,
            file: PathBuf::from(format!("core/{stem}.hirsel")),
            modules: vec![(*stem).to_string()],
            signatures: true,
        };
        let mode = msrc.mode();
        corpus_sources.push(CorpusSource {
            module: ModulePath {
                package: core_pkg.clone(),
                modules: vec![(*stem).to_string()],
            },
            file: msrc.file.clone(),
            text: (*text).to_string(),
            mode,
        });
        core_sources_meta.push(msrc);
    }

    let (os_path, ui_path) = if os_file.is_dir() {
        (os_file.join("os.hirsel"), os_file.join("ui.hirsel"))
    } else {
        (os_file.to_path_buf(), os_file.with_file_name("ui.hirsel"))
    };

    let os_text = std::fs::read_to_string(&os_path).unwrap_or_else(|_| EMBEDDED_OS_HIRSEL.to_string());
    let os_msrc = ModuleSource {
        foreign: None,
        captured: None,
        file: os_path.clone(),
        modules: vec!["os".to_string()],
        signatures: false,
    };
    let os_mode = os_msrc.mode();
    corpus_sources.push(CorpusSource {
        module: ModulePath {
            package: os_pkg.clone(),
            modules: vec!["os".to_string()],
        },
        file: os_path,
        text: os_text,
        mode: os_mode,
    });

    let ui_text = std::fs::read_to_string(&ui_path).unwrap_or_else(|_| EMBEDDED_UI_HIRSEL.to_string());
    let ui_msrc = ModuleSource {
        foreign: None,
        captured: None,
        file: ui_path.clone(),
        modules: vec!["ui".to_string()],
        signatures: false,
    };
    let ui_mode = ui_msrc.mode();
    corpus_sources.push(CorpusSource {
        module: ModulePath {
            package: ui_pkg.clone(),
            modules: vec!["ui".to_string()],
        },
        file: ui_path,
        text: ui_text,
        mode: ui_mode,
    });

    let core_modules = core_sources_meta.len();
    let os_modules = 2usize;

    let mut manifest = CorpusManifest {
        core: core_pkg.clone(),
        packages: vec![
            PackageManifest {
                namespace: None,
                package: core_pkg.clone(),
                dependencies: Vec::new(),
                sources: core_sources_meta,
                toolchain: true,
            },
            PackageManifest {
                namespace: None,
                package: os_pkg.clone(),
                dependencies: vec![core_pkg.clone()],
                sources: vec![os_msrc],
                toolchain: false,
            },
            PackageManifest {
                namespace: None,
                package: ui_pkg,
                dependencies: vec![core_pkg, os_pkg],
                sources: vec![ui_msrc],
                toolchain: false,
            },
        ],
    };
    manifest.normalise(None);
    let mut ordered_sources = Vec::with_capacity(corpus_sources.len());
    for pkg in &manifest.packages {
        for s in &pkg.sources {
            let mpath = ModulePath {
                package: pkg.package.clone(),
                modules: s.modules.clone(),
            };
            if let Some(cs) = corpus_sources.iter().find(|c| c.module == mpath) {
                ordered_sources.push(cs.clone());
            }
        }
    }
    let corpus = Corpus {
        manifest,
        sources: ordered_sources,
    };
    let parsed = corpus.parse();
    let index = corpus.index(&parsed);

    let syntax_files: Vec<SyntaxFile> = parsed.files.into_iter().map(|p| p.syntax).collect();
    let modules: Vec<ModuleInput> = corpus
        .sources
        .iter()
        .zip(syntax_files.iter())
        .enumerate()
        .map(|(sid, (s, syn))| ModuleInput {
            source: SourceId(sid as u32),
            id: index.module(&s.module).unwrap(),
            syntax: syn.clone(),
        })
        .collect();

    let mut scratch = ResolutionScratch::default();
    let resolutions: Vec<Vec<Arc<Resolution>>> = modules
        .iter()
        .map(|m| {
            m.syntax
                .items()
                .enumerate()
                .map(|(i, item)| Arc::new(scratch.resolve(&index, m.id, m.source, i as u32, item)))
                .collect()
        })
        .collect();

    let program = Program::declare_resolved(&index, &modules, resolutions);
    if !program.refusals.is_empty() {
        let errs: Vec<String> = program
            .refusals
            .iter()
            .take(8)
            .map(|r| format!("{}: {}", r.rule, r.message))
            .collect();
        return Err(format!("base library declaration refusals: {}", errs.join("; ")));
    }

    let mut base_defs = HashMap::new();
    for f in 0..program.fns.len() {
        let path = program.fns[f].path.clone();
        if program.fns[f].body.is_none() {
            continue;
        }
        let mut emitter = Emitter::new();
        let check: CoreCheck = program.check_lower(f, &mut emitter);
        emitter.seal();
        if !check.refusals.is_empty()
            && (path.0.package.name == "os" || path.0.package.name == "ui")
        {
            let errs: Vec<String> = check
                .refusals
                .iter()
                .map(|r| format!("{}: [{}] {}", path, r.rule, r.message))
                .collect();
            return Err(format!("os/ui library body refusal: {}", errs.join("; ")));
        }
        if check.refusals.is_empty() && check.gaps.is_empty() {
            if let Some(func_id) = check.function {
                base_defs.insert(
                    path,
                    LoweredDef {
                        module: emitter.module,
                        function: func_id,
                        template: check.template,
                    },
                );
            }
        }
    }

    Ok(CachedBase {
        manifest: corpus.manifest,
        sources: corpus.sources,
        base_defs,
        core_modules,
        os_modules,
    })
}

fn is_top_level_decl_start(trimmed: &str) -> bool {
    trimmed.starts_with("fn ")
        || trimmed.starts_with("pub fn ")
        || trimmed.starts_with("type ")
        || trimmed.starts_with("pub type ")
        || trimmed.starts_with("record ")
        || trimmed.starts_with("pub record ")
        || trimmed.starts_with("enum ")
        || trimmed.starts_with("pub enum ")
        || trimmed.starts_with("struct ")
        || trimmed.starts_with("pub struct ")
        || trimmed.starts_with("const ")
        || trimmed.starts_with("pub const ")
}

fn brace_delta(line: &str) -> i32 {
    let mut delta = 0i32;
    let mut in_str = false;
    let mut esc = false;
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if !in_str && b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            break;
        }
        if esc {
            esc = false;
        } else if b == b'\\' && in_str {
            esc = true;
        } else if b == b'"' {
            in_str = !in_str;
        } else if !in_str {
            if b == b'{' {
                delta += 1;
            } else if b == b'}' {
                delta -= 1;
            }
        }
        i += 1;
    }
    delta
}

/// Wraps top-level scripts into `pub fn main(input: Stdin, out: Stdout) waits`,
/// automatically hoisting any top-level `fn`/`type`/`struct`/`enum`/`const` declarations
/// outside `main` so REPL definitions and runnable Units can freely mix helper functions
/// with executable OS statements!
fn wrap_if_script(raw: &str) -> (String, usize) {
    let has_main = raw.lines().any(|l| {
        let t = l.trim_start();
        t.starts_with("pub fn main(") || t.starts_with("fn main(")
    });
    if has_main {
        return (raw.to_string(), 0);
    }

    let mut decl_lines = Vec::<&str>::new();
    let mut stmt_lines = Vec::<&str>::new();
    let mut in_decl = false;
    let mut depth = 0i32;

    for line in raw.lines() {
        let trimmed = line.trim_start();
        if !in_decl && is_top_level_decl_start(trimmed) {
            in_decl = true;
            depth = brace_delta(line);
            decl_lines.push(line);
            if depth <= 0 && (line.contains('}') || !line.contains('{')) {
                in_decl = false;
                depth = 0;
            }
        } else if in_decl {
            depth += brace_delta(line);
            decl_lines.push(line);
            if depth <= 0 {
                in_decl = false;
                depth = 0;
            }
        } else {
            stmt_lines.push(line);
        }
    }

    let mut wrapped = String::with_capacity(raw.len() + 160);
    for d in &decl_lines {
        wrapped.push_str(d);
        wrapped.push('\n');
    }
    let line_offset = decl_lines.len() + 2;
    wrapped.push_str("pub fn main(input: Stdin, out: Stdout) waits {\n");
    wrapped.push_str("    let mut ctx = os.open(input, out)\n");
    for s in &stmt_lines {
        wrapped.push_str("    ");
        wrapped.push_str(s);
        wrapped.push('\n');
    }
    wrapped.push_str("}\n");
    (wrapped, line_offset)
}

fn format_refusal(
    r: &hirsel_core_resolve::Refusal,
    index: &NameIndex,
    sources: &[CorpusSource],
    syntax_files: &[SyntaxFile],
    line_offset: usize,
) -> String {
    let mpath = index.module_path(r.primary.module);
    if let Some(pos) = sources.iter().position(|s| s.module == mpath) {
        let syn = &syntax_files[pos];
        if let Some(item) = syn.items.get(r.primary.item as usize) {
            let offset = (item.file_offset + r.primary.span.start) as usize;
            let text = &sources[pos].text;
            let clamped = offset.min(text.len());
            let before = &text[..clamped];
            let raw_line = before.matches('\n').count() + 1;
            let line = raw_line.saturating_sub(line_offset).max(1);
            let col = before.rsplit('\n').next().unwrap_or("").chars().count() + 1;
            return format!("{}:{} [{}] {}", line, col, r.rule, r.message);
        }
    }
    format!("[{}] {}", r.rule, r.message)
}

fn compile_to_joined(
    base: &CachedBase,
    source: &str,
    check_only: bool,
) -> Result<(Option<(Module, FuncId, usize)>, u64), (Vec<String>, u64)> {
    let t0 = Instant::now();
    let (source_text, line_offset) = wrap_if_script(source);

    let script_pkg = pkg_id("script");
    let script_src = ModuleSource {
        foreign: None,
        captured: None,
        file: PathBuf::from("<script.hirsel>"),
        modules: vec!["main".into()],
        signatures: false,
    };
    let script_mode = script_src.mode();
    let mut manifest = base.manifest.clone();
    manifest.packages.push(PackageManifest {
        namespace: None,
        package: script_pkg.clone(),
        dependencies: vec![pkg_id("core"), pkg_id("os"), pkg_id("ui")],
        sources: vec![script_src],
        toolchain: false,
    });

    let mut sources = base.sources.clone();
    sources.push(CorpusSource {
        module: ModulePath {
            package: script_pkg.clone(),
            modules: vec!["main".into()],
        },
        file: PathBuf::from("<script.hirsel>"),
        text: source_text.clone(),
        mode: script_mode,
    });

    let corpus = Corpus { manifest, sources };
    let parsed = corpus.parse();
    let index = corpus.index(&parsed);

    let mut diagnostics = Vec::new();
    if let Some(script_out) = parsed.files.last() {
        for err in &script_out.diagnostics {
            let off = (err.primary.start as usize).min(source_text.len());
            let before = &source_text[..off];
            let line = (before.matches('\n').count() + 1).saturating_sub(line_offset).max(1);
            let col = before.rsplit('\n').next().unwrap_or("").chars().count() + 1;
            diagnostics.push(format!("{line}:{col} [syntax] {}", err.message));
        }
    }
    if !diagnostics.is_empty() {
        return Err((diagnostics, t0.elapsed().as_millis() as u64));
    }

    let syntax_files: Vec<SyntaxFile> = parsed.files.into_iter().map(|p| p.syntax).collect();
    let modules: Vec<ModuleInput> = corpus
        .sources
        .iter()
        .zip(syntax_files.iter())
        .enumerate()
        .map(|(sid, (s, syn))| ModuleInput {
            source: SourceId(sid as u32),
            id: index.module(&s.module).unwrap(),
            syntax: syn.clone(),
        })
        .collect();

    let mut scratch = ResolutionScratch::default();
    let resolutions: Vec<Vec<Arc<Resolution>>> = modules
        .iter()
        .map(|m| {
            m.syntax
                .items()
                .enumerate()
                .map(|(i, item)| Arc::new(scratch.resolve(&index, m.id, m.source, i as u32, item)))
                .collect()
        })
        .collect();

    let entry_path = DefPath::from_full("script@1/main/main").unwrap();
    let program = Program::declare_resolved(&index, &modules, resolutions);

    for r in &program.refusals {
        if index.module_path(r.primary.module).package == script_pkg {
            diagnostics.push(format_refusal(r, &index, &corpus.sources, &syntax_files, line_offset));
        }
    }
    for g in &program.gaps {
        if index.module_path(g.site.module).package == script_pkg {
            diagnostics.push(format!("[unsupported] {}", g.what));
        }
    }

    let mut script_defs: HashMap<DefPath, LoweredDef> = HashMap::new();
    for f in 0..program.fns.len() {
        if program.fns[f].path.0.package != script_pkg {
            continue;
        }
        let path = program.fns[f].path.clone();
        if program.fns[f].body.is_none() {
            continue;
        }
        let mut emitter = Emitter::new();
        let check = program.check_lower(f, &mut emitter);
        emitter.seal();
        for r in &check.refusals {
            diagnostics.push(format_refusal(r, &index, &corpus.sources, &syntax_files, line_offset));
        }
        for g in &check.gaps {
            diagnostics.push(format!("[unsupported] {}", g.what));
        }
        if let Some(func_id) = check.function {
            script_defs.insert(
                path,
                LoweredDef {
                    module: emitter.module,
                    function: func_id,
                    template: check.template,
                },
            );
        }
    }

    if !diagnostics.is_empty() {
        return Err((diagnostics, t0.elapsed().as_millis() as u64));
    }
    if !script_defs.contains_key(&entry_path) {
        return Err((
            vec!["missing entry function `main`".to_string()],
            t0.elapsed().as_millis() as u64,
        ));
    }

    if check_only {
        return Ok((None, t0.elapsed().as_millis() as u64));
    }

    // Materialize reachable closure starting from `script@1/main/main`
    let root = Identity::plain(entry_path);
    let target = current_target();
    let mut resolver = Resolver::default();
    let mut queue = VecDeque::new();
    let mut seen = HashSet::new();
    let mut materialized_list: Vec<(Identity, Option<Module>, FuncId)> = Vec::new();

    queue.push_back(root.clone());
    seen.insert(root.clone());

    while let Some(ident) = queue.pop_front() {
        let args = resolver
            .arguments(&ident)
            .map_err(|h| (vec![format!("missing type closure {h:?} for {}", ident.definition)], t0.elapsed().as_millis() as u64))?;

        let mat = if hirsel_core_front::is_glue(&ident.definition) {
            hirsel_core_materialize::materialize_glue(&ident, &args, target)
        } else {
            let def = script_defs
                .get(&ident.definition)
                .or_else(|| base.base_defs.get(&ident.definition))
                .ok_or_else(|| (vec![format!("missing lowered body for {}", ident.definition)], t0.elapsed().as_millis() as u64))?;
            let published = Published {
                module: &def.module,
                function: def.function,
                template: def.template.as_ref(),
            };
            hirsel_core_materialize::materialize(&published, &ident, &args, target)
        };

        let mat = mat.map_err(|e| (vec![format!("materialize {}: {e}", ident.definition)], t0.elapsed().as_millis() as u64))?;
        resolver.add(&mat.children);
        for child in &mat.children {
            if seen.insert(child.identity.clone()) {
                queue.push_back(child.identity.clone());
            }
        }
        materialized_list.push((ident, mat.module, mat.function));
    }

    let units: Vec<Unit<'_>> = materialized_list
        .iter()
        .map(|(ident, mod_opt, func_id)| {
            let module: &Module = match mod_opt {
                Some(m) => m,
                None => script_defs
                    .get(&ident.definition)
                    .or_else(|| base.base_defs.get(&ident.definition))
                    .map(|d| &d.module)
                    .expect("non-generic module"),
            };
            Unit {
                identity: ident,
                module,
                function: *func_id,
            }
        })
        .collect();

    let (joined, entry_fn) = hirsel_core_materialize::join(&units, &root)
        .map_err(|e| (vec![format!("join IR failed: {e}")], t0.elapsed().as_millis() as u64))?;
    let fn_count = joined.functions.len();
    Ok((Some((joined, entry_fn, fn_count)), t0.elapsed().as_millis() as u64))
}

fn execute_joined(
    joined: &Module,
    entry_fn: FuncId,
    stdin: &str,
    limit_bytes: u64,
    compile_ms: u64,
    unit_meta: Option<Value>,
) -> EvalResponse {
    let t_run = Instant::now();
    let sig_id = joined.functions[entry_fn.index()].signature;
    let param_count = joined.signatures[sig_id.index()].params.len();
    let call_args = vec![0u64; param_count];

    let report = hirsel_core_eval::run_stdio(
        joined,
        entry_fn,
        &call_args,
        limit_bytes.clamp(65_536, 64 * 1024 * 1024),
        stdin.as_bytes(),
        None,
    );
    let run_ms = t_run.elapsed().as_millis() as u64;

    let stdout_str = String::from_utf8_lossy(&report.stdout).to_string();
    let stderr_str = String::from_utf8_lossy(&report.stderr).to_string();

    let mut logs = Vec::new();
    let mut ops = Vec::new();
    let mut json_rows = Vec::<Value>::new();
    let mut ui_tree: Option<Value> = None;
    let mut state_updates = Vec::<Value>::new();
    for line in stdout_str.lines() {
        if let Some(msg) = line.strip_prefix("@HIRSEL_LOG ") {
            logs.push(msg.to_string());
        } else if let Some(op_json) = line.strip_prefix("@HIRSEL_OP ") {
            if let Ok(v) = serde_json::from_str::<Value>(op_json) {
                ops.push(v);
            }
        } else if let Some(ui_json) = line.strip_prefix("@HIRSEL_UI ") {
            if let Ok(v) = serde_json::from_str::<Value>(ui_json) {
                ui_tree = Some(v);
            }
        } else if let Some(st_json) = line.strip_prefix("@HIRSEL_STATE ") {
            if let Ok(v) = serde_json::from_str::<Value>(st_json) {
                state_updates.push(v);
            }
        } else if let Some(raw_j) = line.strip_prefix("@HIRSEL_JSON ") {
            if let Ok(v) = serde_json::from_str::<Value>(raw_j) {
                json_rows.push(v);
            } else {
                logs.push(raw_j.to_string());
            }
        } else if !line.trim().is_empty() {
            logs.push(line.to_string());
        }
    }
    let json_out = match json_rows.len() {
        0 => None,
        1 => Some(json_rows.remove(0)),
        _ => Some(Value::Array(json_rows)),
    };

    match report.outcome {
        Outcome::Returned(_) => EvalResponse {
            ok: true,
            diagnostics: Vec::new(),
            stdout: stdout_str,
            stderr: stderr_str,
            logs,
            ops,
            json_out,
            ui_tree,
            state_updates,
            unit_meta,
            used_bytes: report.used,
            compile_ms,
            run_ms,
        },
        Outcome::Failed(causes) => EvalResponse {
            ok: false,
            diagnostics: causes,
            stdout: stdout_str,
            stderr: stderr_str,
            logs,
            ops: Vec::new(),
            json_out: None,
            ui_tree: None,
            state_updates: Vec::new(),
            unit_meta,
            used_bytes: report.used,
            compile_ms,
            run_ms,
        },
        Outcome::Stopped(reason) => EvalResponse {
            ok: false,
            diagnostics: vec![format!("execution stopped: {reason}")],
            stdout: stdout_str,
            stderr: stderr_str,
            logs,
            ops: Vec::new(),
            json_out: None,
            ui_tree: None,
            state_updates: Vec::new(),
            unit_meta,
            used_bytes: report.used,
            compile_ms,
            run_ms,
        },
    }
}

fn handle_request(
    base: &CachedBase,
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
            match compile_to_joined(base, &req.source, false) {
                Ok((Some((joined, entry_fn, functions_count)), compile_ms)) => {
                    let prev_rev = units.get(&name).map(|u| u.rev).unwrap_or(0);
                    let unit = CompiledUnit {
                        name: name.clone(),
                        joined,
                        entry_fn,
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
                            "compiled runnable unit `{name}` (rev {}, {functions_count} IR fns, {compile_ms}ms)",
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
                Ok((None, compile_ms)) => EvalResponse::err(vec!["internal: no joined unit".into()], compile_ms),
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
            execute_joined(&unit.joined, unit.entry_fn, &req.stdin, req.limit_bytes, 0, Some(meta))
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
        _ => match compile_to_joined(base, &req.source, false) {
            Ok((Some((joined, entry_fn, _)), compile_ms)) => {
                execute_joined(&joined, entry_fn, &req.stdin, req.limit_bytes, compile_ms, None)
            }
            Ok((None, compile_ms)) => EvalResponse::err(vec!["internal: no joined unit".into()], compile_ms),
            Err((diags, compile_ms)) => EvalResponse::err(diags, compile_ms),
        },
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

    let banner = json!({
        "ready": true,
        "engine": "hirsel-core-eval",
        "arch": std::env::consts::ARCH,
        "core_modules": base.core_modules,
        "os_modules": base.os_modules,
        "cached_defs": base.base_defs.len(),
        "dynamic_units": true,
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
            Ok(req) => handle_request(&base, &mut units, &req),
            Err(e) => EvalResponse::err(vec![format!("invalid request JSON: {e}")], 0),
        };
        if let Ok(json_line) = serde_json::to_string(&resp) {
            let _ = writeln!(stdout, "{json_line}");
            let _ = stdout.flush();
        }
    }
}
