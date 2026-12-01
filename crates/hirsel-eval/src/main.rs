// hirsel-eval: OS-resident Native Hirsel Compiler, Type-Checker, Dynamic Pack Host, and Runner.
//
// Runs inside an isolated zero-ambient Zircon Job spawned by `hirsel_shell`.
// Preloads Hirsel's `core` + Hirsel-OS's `os` and `ui` libraries ONCE at startup, caches their
// checked declarations & lowered CoreIR bodies, compiles user Units & scripts directly with
// Cranelift into `.hirsel-mod` native machine code, installs them into a Zircon dual-mapped
// W^X RX VMO code slab (`hirsel-code` + `hirsel-pack`), and executes them natively via
// `PlaceSlot` atomic hot-reload and `ContainedWorker`!

use hirsel_code::{Loader, Signature, Worker as LoaderWorker};
use hirsel_core_eval::Outcome;
use hirsel_core_front::{CoreCheck, Emitter, GenericTemplate, ModuleInput, Program};
use hirsel_core_ids::{ContentHash, DefPath, PackageId};
use hirsel_core_ir::{FuncId, Identity, Module};
use hirsel_core_layout::Target;
use hirsel_core_materialize::{Published, Resolver, Unit};
use hirsel_core_resolve::{
    Corpus, CorpusManifest, CorpusSource, ModulePath, ModuleSource, NameIndex, PackageManifest,
    Resolution, ResolutionScratch, SourceId,
};
use hirsel_core_rt::run_stop::{ContainedWorker, Execution};
use hirsel_core_syntax::SyntaxFile;
use hirsel_mod::Mask;
use hirsel_pack::{Place, PlaceSlot};
use hirsel_rt_kernel::Context;
use hirsel_rt_kernel::process::{Config as RtConfig, MainResult};
use hirsel_rt_kernel::run_stop::EndReason;
use hirsel_rt_kernel::tasks::SchedulerProvider;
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

/// Native Cranelift `.hirsel-mod` entry for pure `pub fn main(raw: String) -> String`.
/// Hirsel C-ABI: `(ctx, dest_string_ptr, input_string_ptr, activation_fallback) -> failed_u8`.
#[derive(Clone, Copy)]
#[repr(transparent)]
struct UnitEntry(
    unsafe extern "C" fn(*mut Context, *mut [usize; 3], *const [usize; 3], u64) -> u8,
);

// SAFETY: matches the exact CoreIR C ABI emitted by hirsel-cranelift for `fn(String) -> String`.
unsafe impl Signature for UnitEntry {
    const DIGEST: ContentHash = ContentHash([
        0x48, 0x4f, 0x53, 0x5f, 0x55, 0x4e, 0x49, 0x54, 0x5f, 0x45, 0x4e, 0x54, 0x52, 0x59, 0x5f,
        0x56, 0x31, 0x5f, 0x53, 0x54, 0x52, 0x5f, 0x54, 0x4f, 0x5f, 0x53, 0x54, 0x52, 0x00, 0x00,
        0x00, 0x01,
    ]);
}

struct PackRuntime<'a> {
    loader: &'static Loader,
    loader_worker: LoaderWorker,
    worker: &'a mut ContainedWorker,
    compile_seq: u64,
}

enum UnitBackend {
    Native {
        slot: PlaceSlot<UnitEntry>,
        place: Place<()>,
        mod_bytes: usize,
    },
    Interpreted {
        joined: Module,
        entry_fn: FuncId,
    },
}

struct CompiledUnit {
    name: String,
    backend: UnitBackend,
    functions_count: usize,
    compile_ms: u64,
    rev: u64,
    runs: u64,
}

impl CompiledUnit {
    fn meta_json(&self) -> Value {
        let (engine, mod_bytes) = match &self.backend {
            UnitBackend::Native { mod_bytes, .. } => ("hirsel-pack-cranelift", *mod_bytes),
            UnitBackend::Interpreted { .. } => ("hirsel-core-eval", 0),
        };
        json!({
            "name": self.name,
            "rev": self.rev,
            "functions": self.functions_count,
            "mod_bytes": mod_bytes,
            "compile_ms": self.compile_ms,
            "runs": self.runs,
            "engine": engine,
        })
    }
}

fn current_target() -> Target {
    hirsel_code::TARGET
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
            syntax: syn.clone().into(),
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

    let mut wrapped = String::with_capacity(raw.len() + 180);
    for d in &decl_lines {
        wrapped.push_str(d);
        wrapped.push('\n');
    }
    let line_offset = decl_lines.len() + 2;
    wrapped.push_str("pub fn main(raw: String) -> String {\n");
    wrapped.push_str("    let mut ctx = os.open(raw)\n");
    for s in &stmt_lines {
        wrapped.push_str("    ");
        wrapped.push_str(s);
        wrapped.push('\n');
    }
    wrapped.push_str("    os.finish(take ctx)\n");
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
            syntax: syn.clone().into(),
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
    let mut const_cache: HashMap<DefPath, hirsel_core_ir::StaticValue> = HashMap::new();
    let (joined, entry_fn) =
        materialize_join_and_bind(&root, &script_defs, &base.base_defs, target, &mut const_cache)
            .map_err(|e| (vec![e], t0.elapsed().as_millis() as u64))?;
    let fn_count = joined.functions.len();
    Ok((Some((joined, entry_fn, fn_count)), t0.elapsed().as_millis() as u64))
}

fn materialize_join_and_bind(
    root: &Identity,
    script_defs: &HashMap<DefPath, LoweredDef>,
    base_defs: &HashMap<DefPath, LoweredDef>,
    target: hirsel_core_layout::Target,
    const_cache: &mut HashMap<DefPath, hirsel_core_ir::StaticValue>,
) -> Result<(Module, FuncId), String> {
    let mut resolver = Resolver::default();
    let mut queue = VecDeque::new();
    let mut seen = HashSet::new();
    let mut materialized_list: Vec<(Identity, Option<Module>, FuncId)> = Vec::new();

    queue.push_back(root.clone());
    seen.insert(root.clone());

    while let Some(ident) = queue.pop_front() {
        let args = resolver
            .arguments(&ident)
            .map_err(|h| format!("missing type closure {h:?} for {}", ident.definition))?;

        let mat = if hirsel_core_front::is_glue(&ident.definition) {
            hirsel_core_materialize::materialize_glue(&ident, &args, target)
        } else {
            let def = script_defs
                .get(&ident.definition)
                .or_else(|| base_defs.get(&ident.definition))
                .ok_or_else(|| format!("missing lowered body for {}", ident.definition))?;
            let published = Published {
                module: &def.module,
                function: def.function,
                template: def.template.as_ref(),
            };
            hirsel_core_materialize::materialize(&published, &ident, &args, target)
        };

        let mat = mat.map_err(|e| format!("materialize {}: {e}", ident.definition))?;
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
                    .or_else(|| base_defs.get(&ident.definition))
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

    let (joined, entry_fn) = hirsel_core_materialize::join(&units, root)
        .map_err(|e| format!("join IR failed: {e}"))?;
    let mut joined = hirsel_core_ir::select_target(&joined, target).into_owned();

    // Evaluate and bind any Static::Computed constants (LANG-20) before eval/emission.
    let needed: Vec<DefPath> = joined
        .statics
        .iter()
        .filter_map(|s| match s {
            hirsel_core_ir::Static::Computed { constant, .. } => Some(constant.clone()),
            _ => None,
        })
        .collect();
    for constant in needed {
        if const_cache.contains_key(&constant) {
            continue;
        }
        let c_root = Identity::plain(constant.clone());
        let (c_mod, c_entry) =
            materialize_join_and_bind(&c_root, script_defs, base_defs, target, const_cache)?;
        let pure = hirsel_core_eval::PureModule::new(&c_mod);
        let mut run = hirsel_core_eval::run_pure(
            &pure,
            c_entry,
            &[],
            hirsel_core_eval::PureInput::constant(),
        );
        let sig = &c_mod.signatures[c_mod.functions[c_entry.index()].signature.index()];
        let ty = match (sig.dest, sig.results.first()) {
            (Some(t), _) => Some(hirsel_core_layout::FieldTy::Inline(
                hirsel_core_layout::TypeRef(t.0),
            )),
            (None, Some(hirsel_core_layout::Ty::Scalar(s))) => {
                Some(hirsel_core_layout::FieldTy::Scalar(*s))
            }
            _ => None,
        };
        let val = match &run.outcome {
            hirsel_core_eval::Outcome::Returned(bits) => {
                let recipes = hirsel_core_layout::compute(&c_mod.types)
                    .map_err(|e| format!("layout computed constant {constant}: {e:?}"))?;
                match (&ty, &run.destination) {
                    (Some(hirsel_core_layout::FieldTy::Inline(_)), Some(_))
                        if run.held_bytes.is_some() =>
                    {
                        hirsel_core_ir::StaticValue::Bytes(
                            run.held_bytes.take().unwrap_or_default(),
                        )
                    }
                    (Some(ty @ hirsel_core_layout::FieldTy::Inline(_)), Some(bytes)) => {
                        hirsel_core_ir::static_data::read_value(ty, bytes, &c_mod.types, &recipes)
                    }
                    (Some(_), _) => {
                        hirsel_core_ir::StaticValue::Bits(bits.first().copied().unwrap_or(0))
                    }
                    (None, _) => hirsel_core_ir::StaticValue::Fields {
                        case: None,
                        fields: vec![],
                    },
                }
            }
            other => {
                return Err(format!("computed constant {constant} did not return: {other:?}"));
            }
        };
        const_cache.insert(constant, val);
    }
    joined
        .bind_constants(|c| const_cache.get(c).cloned())
        .map_err(|c| format!("unbound computed constant {c}"))?;

    Ok((joined, entry_fn))
}

fn is_pure_str_unit(joined: &Module, entry_fn: FuncId) -> bool {
    let f = &joined.functions[entry_fn.index()];
    let sig = &joined.signatures[f.signature.index()];
    sig.dest.is_some()
        && sig.results.is_empty()
        && sig.params.len() == 1
        && matches!(sig.params[0], hirsel_core_ir::Param::Address { .. })
}

fn emit_site_support(target: Target, obj_bytes: &[u8]) -> Result<Vec<u8>, String> {
    use object::{Object as _, ObjectSymbol as _};
    let parsed = object::File::parse(obj_bytes).map_err(|e| format!("parse elf obj: {e}"))?;
    let arch = match target.arch() {
        hirsel_core_layout::Arch::X86_64 => object::Architecture::X86_64,
        hirsel_core_layout::Arch::Aarch64 => object::Architecture::Aarch64,
    };
    let mut support = object::write::Object::new(
        object::BinaryFormat::Elf,
        arch,
        object::Endianness::Little,
    );
    let mut seen = HashSet::<String>::new();
    let mut ordinal = 1u64;
    for sym in parsed.symbols() {
        if !sym.is_undefined() {
            continue;
        }
        let Ok(name) = sym.name() else { continue };
        if name.starts_with("hirsel_core_site_") && seen.insert(name.to_string()) {
            support.add_symbol(object::write::Symbol {
                name: name.as_bytes().to_vec(),
                value: ordinal,
                size: 0,
                kind: object::SymbolKind::Data,
                scope: object::SymbolScope::Linkage,
                weak: false,
                section: object::write::SymbolSection::Absolute,
                flags: object::SymbolFlags::None,
            });
            ordinal += 1;
        }
    }
    support.write().map_err(|e| format!("write support elf: {e}"))
}

fn compile_to_hirsel_mod(
    joined: &Module,
    entry_fn: FuncId,
    unit_tag: &str,
    seq: u64,
) -> Result<(Vec<u8>, ContentHash), String> {
    let target = current_target();
    let layouts =
        hirsel_core_layout::compute(&joined.types).map_err(|e| format!("layout compute: {e:?}"))?;
    let symbols = joined.link_symbols();
    let entry_symbol = symbols[entry_fn.index()].clone();
    let obj_key = ContentHash::of_parts(
        "hirsel-os.unit-obj.v1",
        [
            unit_tag.as_bytes(),
            &seq.to_le_bytes(),
            entry_symbol.as_bytes(),
        ],
    );
    let object = hirsel_cranelift::core::emit_object_with_layouts(
        joined,
        &layouts,
        &hirsel_cranelift::core::Options {
            target: target.triple(),
            optimize: true,
            debug_lines: false,
        },
        obj_key,
    )
    .map_err(|e| format!("cranelift codegen: {e:?}"))?;

    let support = emit_site_support(target, &object.bytes)?;
    let entry_id = ContentHash::of_parts("hirsel-os.unit-entry-id.v1", [entry_symbol.as_bytes()]);
    let header = hirsel_mod::Header {
        target,
        backend: hirsel_mod::Backend::Cranelift,
        policy: 0,
        abi: hirsel_mod::abi(),
        compiler: hirsel_compiler_id::IDENTITY.0,
        coreir: obj_key,
        text_align: 64,
        data_align: 64,
    };
    let root = hirsel_native_link::module_link::Root {
        role: hirsel_mod::EntryRole::Callable,
        identity: Some(entry_id),
        symbol: &entry_symbol,
        descriptor: None,
        signature: UnitEntry::DIGEST,
        waits: false,
    };
    let image = hirsel_native_link::module_link::link(
        header,
        &[&support, &object.bytes],
        &[root],
        Vec::new(),
        None,
    )
    .map_err(|e| format!("hirsel-mod link: {e}"))?;
    Ok((image.encode(), entry_id))
}

unsafe extern "C" fn silent_diag(_: *mut u8, _: *const u8, _: usize) {}

struct NativeRunState<'a> {
    entry: UnitEntry,
    input: &'a str,
    output: String,
    used_bytes: u64,
}

unsafe extern "C" fn native_unit_trampoline(
    context: *mut Context,
    config: *const RtConfig,
    _out: *mut MainResult,
) -> u8 {
    unsafe {
        let st = &mut *(*config).state.cast::<NativeRunState<'_>>();
        let before = (*context).available();
        let in_carrier: [usize; 3] = [st.input.as_ptr().addr(), st.input.len(), 0];
        let mut out_carrier: [usize; 3] = [0; 3];
        let failed = (st.entry.0)(context, &raw mut out_carrier, &raw const in_carrier, 0);
        let after = (*context).available();
        st.used_bytes = before.saturating_sub(after);
        if failed == 0 && out_carrier[1] > 0 && out_carrier[0] != 0 {
            let slice = std::slice::from_raw_parts(out_carrier[0] as *const u8, out_carrier[1]);
            st.output = String::from_utf8_lossy(slice).into_owned();
        }
        failed
    }
}

fn parse_hirsel_output(
    stdout_str: String,
    stderr_str: String,
    ok: bool,
    diagnostics: Vec<String>,
    used_bytes: u64,
    compile_ms: u64,
    run_ms: u64,
    unit_meta: Option<Value>,
) -> EvalResponse {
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

    if ok {
        EvalResponse {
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
            used_bytes,
            compile_ms,
            run_ms,
        }
    } else {
        EvalResponse {
            ok: false,
            diagnostics,
            stdout: stdout_str,
            stderr: stderr_str,
            logs,
            ops: Vec::new(),
            json_out: None,
            ui_tree: None,
            state_updates: Vec::new(),
            unit_meta,
            used_bytes,
            compile_ms,
            run_ms,
        }
    }
}

fn execute_native_place(
    pack: &mut PackRuntime<'_>,
    place: &Place<()>,
    stdin: &str,
    limit_bytes: u64,
    compile_ms: u64,
    unit_meta: Option<Value>,
) -> EvalResponse {
    let t_run = Instant::now();
    let root_limit = limit_bytes.clamp(256 * 1024, 64 * 1024 * 1024);
    let mut output = String::new();
    let mut used_bytes = 0u64;
    let runtime = &mut *pack.worker;
    let dispatched = place.dispatch(&mut pack.loader_worker, 0, |entry: UnitEntry, execution: &Execution, _| {
        let mut st = NativeRunState {
            entry,
            input: stdin,
            output: String::new(),
            used_bytes: 0,
        };
        let config = RtConfig {
            launch: std::ptr::null(),
            describe_output: None,
            root_limit,
            args: std::ptr::null(),
            args_len: 0,
            grants: std::ptr::null(),
            grants_len: 0,
            provider: std::ptr::null(),
            state: (&raw mut st).cast(),
            diagnostic: silent_diag,
            describe: None,
            scheduler: SchedulerProvider::default(),
            stop_fd: 2,
            capabilities: std::ptr::null(),
            capabilities_len: 0,
            close_grants: None,
        };
        let res = unsafe { runtime.run(execution, &config, native_unit_trampoline) };
        (res, st.output, st.used_bytes)
    });
    let run_ms = t_run.elapsed().as_millis() as u64;

    match dispatched {
        Ok(Some((Ok(0), out, used))) => {
            output = out;
            used_bytes = used;
            parse_hirsel_output(
                output,
                String::new(),
                true,
                Vec::new(),
                used_bytes,
                compile_ms,
                run_ms,
                unit_meta,
            )
        }
        Ok(Some((Ok(code), out, used))) => parse_hirsel_output(
            out,
            String::new(),
            false,
            vec![format!("native unit failed with status {code}")],
            used,
            compile_ms,
            run_ms,
            unit_meta,
        ),
        Ok(Some((Err(EndReason::RunStop(stop)), out, used))) => {
            let name = String::from_utf8_lossy(stop.as_bytes()).into_owned();
            parse_hirsel_output(
                out,
                String::new(),
                false,
                vec![format!("native execution stopped: {name}")],
                used,
                compile_ms,
                run_ms,
                unit_meta,
            )
        }
        Ok(Some((Err(EndReason::HostStop), out, used))) => parse_hirsel_output(
            out,
            String::new(),
            false,
            vec!["native execution stopped: host stop".to_string()],
            used,
            compile_ms,
            run_ms,
            unit_meta,
        ),
        Ok(None) => EvalResponse::err(vec!["unit slot is empty".into()], compile_ms),
        Err(e) => {
            let _ = (output, used_bytes);
            EvalResponse::err(vec![format!("native dispatch error: {e:?}")], compile_ms)
        }
    }
}

fn install_native_place(
    pack: &mut PackRuntime<'_>,
    joined: &Module,
    entry_fn: FuncId,
    unit_tag: &str,
    existing_slot: Option<(PlaceSlot<UnitEntry>, u64)>,
) -> Result<(PlaceSlot<UnitEntry>, Place<()>, usize), String> {
    pack.compile_seq += 1;
    let (mod_bytes, entry_id) = compile_to_hirsel_mod(joined, entry_fn, unit_tag, pack.compile_seq)?;
    let mod_len = mod_bytes.len();
    pack.loader
        .admit_module(&mod_bytes)
        .map_err(|e| format!("admit_module: {e:?}"))?;
    let image = pack
        .loader
        .image(&mod_bytes, true)
        .map_err(|e| format!("loader.image: {e:?}"))?;
    let entry = image
        .resolve::<UnitEntry>(&entry_id)
        .map_err(|e| format!("image.resolve: {e:?}"))?;
    let code = image
        .code::<UnitEntry>(&entry_id)
        .map_err(|e| format!("image.code: {e:?}"))?;
    let registered = code
        .register([entry.candidate()])
        .map_err(|e| format!("code.register: {e:?}"))?;
    let (slot, expected) = match existing_slot {
        Some((s, v)) => (s, v),
        None => (
            PlaceSlot::new(pack.loader).map_err(|e| format!("PlaceSlot::new: {e:?}"))?,
            0,
        ),
    };
    let place = slot
        .activate(expected, |_| Ok::<_, std::convert::Infallible>((registered, ())))
        .map_err(|e| format!("PlaceSlot::activate: {e:?}"))?;
    Ok((slot, place, mod_len))
}

fn execute_interpreted(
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
    match report.outcome {
        Outcome::Returned(_) => parse_hirsel_output(
            stdout_str,
            stderr_str,
            true,
            Vec::new(),
            report.used,
            compile_ms,
            run_ms,
            unit_meta,
        ),
        Outcome::Failed(causes) => parse_hirsel_output(
            stdout_str,
            stderr_str,
            false,
            causes,
            report.used,
            compile_ms,
            run_ms,
            unit_meta,
        ),
        Outcome::Stopped(reason) => parse_hirsel_output(
            stdout_str,
            stderr_str,
            false,
            vec![format!("execution stopped: {reason}")],
            report.used,
            compile_ms,
            run_ms,
            unit_meta,
        ),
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
