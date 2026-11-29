// Interactive Hirsel REPL & Dynamic Runnable Unit Store (`repl.rs`).
//
// Accumulates live Hirsel declarations (`fn`, `struct`, `enum`, `type`, `const`) and
// persistent `let` bindings in an interactive REPL session, evaluates expressions/statements
// immediately via OS-resident `bin/hirsel-eval`, and dynamically compiles any REPL session
// or named snippet into a pre-compiled CoreIR `Unit` persisted on Fxfs (`/data/units/<name>.hirsel`)
// that can be invoked directly as a shell command (`<name> [args...]`) with 0ms compile overhead!

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;

const UNITS_DIR: &str = "/data/units";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UnitRecord {
    pub name: String,
    pub source: String,
    pub rev: u64,
    pub functions: usize,
    pub compile_ms: u64,
    pub runs: u64,
    pub lines: usize,
}

#[derive(Clone, Debug, Default)]
pub struct HirselReplState {
    pub active: bool,
    pub paste_active: bool,
    pub paste_target_unit: Option<String>,
    pub paste_buf: Vec<String>,
    pub decls: Vec<String>,
    pub stmts: Vec<String>,
    pub history: Vec<String>,
    pub units: BTreeMap<String, UnitRecord>,
}

impl HirselReplState {
    pub fn load() -> Self {
        let mut units = BTreeMap::new();
        let _ = std::fs::create_dir_all(UNITS_DIR);
        if let Ok(rd) = std::fs::read_dir(UNITS_DIR) {
            for ent in rd.flatten() {
                let p = ent.path();
                if p.extension().and_then(|e| e.to_str()) == Some("hirsel") {
                    if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                        if let Ok(source) = std::fs::read_to_string(&p) {
                            let lines = source.lines().count();
                            units.insert(
                                stem.to_string(),
                                UnitRecord {
                                    name: stem.to_string(),
                                    source,
                                    rev: 1,
                                    functions: 0,
                                    compile_ms: 0,
                                    runs: 0,
                                    lines,
                                },
                            );
                        }
                    }
                }
            }
        }
        Self {
            active: false,
            paste_active: false,
            paste_target_unit: None,
            paste_buf: Vec::new(),
            decls: Vec::new(),
            stmts: Vec::new(),
            history: Vec::new(),
            units,
        }
    }

    pub fn unit_path(name: &str) -> PathBuf {
        PathBuf::from(UNITS_DIR).join(format!("{name}.hirsel"))
    }

    pub fn is_valid_unit_name(name: &str) -> bool {
        !name.is_empty()
            && name.len() <= 48
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            && name.as_bytes()[0].is_ascii_alphabetic()
    }

    pub fn is_declaration(line: &str) -> bool {
        let t = line.trim_start();
        t.starts_with("fn ")
            || t.starts_with("pub fn ")
            || t.starts_with("type ")
            || t.starts_with("pub type ")
            || t.starts_with("record ")
            || t.starts_with("pub record ")
            || t.starts_with("struct ")
            || t.starts_with("pub struct ")
            || t.starts_with("enum ")
            || t.starts_with("pub enum ")
            || t.starts_with("const ")
            || t.starts_with("pub const ")
    }

    pub fn is_binding(line: &str) -> bool {
        line.trim_start().starts_with("let ")
    }

    /// Assembles the full Hirsel source for the current REPL session plus an optional
    /// candidate line to type-check/evaluate.
    pub fn build_source(&self, extra_decl: Option<&str>, extra_stmt: Option<&str>) -> String {
        let mut out = String::new();
        for d in &self.decls {
            out.push_str(d);
            out.push('\n');
        }
        if let Some(ed) = extra_decl {
            out.push_str(ed);
            out.push('\n');
        }
        for s in &self.stmts {
            out.push_str(s);
            out.push('\n');
        }
        if let Some(es) = extra_stmt {
            out.push_str(es);
            out.push('\n');
        }
        out
    }

    /// Builds a clean runnable Unit source from the current REPL buffer.
    pub fn snapshot_unit_source(&self) -> String {
        let src = self.build_source(None, None);
        if src.trim().is_empty() {
            "os.print(mut ctx, \"empty unit\")\n".to_string()
        } else {
            src
        }
    }

    pub fn record_compiled_unit(
        &mut self,
        name: &str,
        source: String,
        meta: Option<&Value>,
    ) -> UnitRecord {
        let _ = std::fs::create_dir_all(UNITS_DIR);
        if let Ok(mut f) = std::fs::File::create(Self::unit_path(name)) {
            use std::io::Write as _;
            let _ = f.write_all(source.as_bytes()).and_then(|_| f.sync_all());
        }
        let prev = self.units.get(name);
        let rev = meta
            .and_then(|m| m["rev"].as_u64())
            .unwrap_or_else(|| prev.map(|p| p.rev + 1).unwrap_or(1));
        let functions = meta
            .and_then(|m| m["functions"].as_u64())
            .unwrap_or(0) as usize;
        let compile_ms = meta
            .and_then(|m| m["compile_ms"].as_u64())
            .unwrap_or(0);
        let lines = source.lines().count();
        let rec = UnitRecord {
            name: name.to_string(),
            source,
            rev,
            functions,
            compile_ms,
            runs: prev.map(|p| p.runs).unwrap_or(0),
            lines,
        };
        self.units.insert(name.to_string(), rec.clone());
        rec
    }

    pub fn remove_unit(&mut self, name: &str) -> bool {
        let _ = std::fs::remove_file(Self::unit_path(name));
        self.units.remove(name).is_some()
    }

    pub fn summary_rows(&self) -> Vec<Value> {
        self.units
            .values()
            .map(|u| {
                json!({
                    "name": u.name,
                    "rev": u.rev,
                    "ir_fns": u.functions,
                    "compile_ms": u.compile_ms,
                    "runs": u.runs,
                    "lines": u.lines,
                })
            })
            .collect()
    }

    pub fn state_json(&self) -> Value {
        json!({
            "active": self.active,
            "paste_active": self.paste_active,
            "paste_lines": self.paste_buf.len(),
            "decls_count": self.decls.len(),
            "stmts_count": self.stmts.len(),
            "decls": self.decls,
            "stmts": self.stmts,
            "source": self.build_source(None, None),
            "units": self.summary_rows(),
        })
    }
}
