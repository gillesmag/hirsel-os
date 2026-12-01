mod format;
mod parser;
mod pipeline;

pub use format::{format_repl_value, format_table_width};
pub use parser::{
    help_value, is_shell_builtin_name, parse_line, sanitize_fs_path, tokenize,
};
pub use pipeline::apply_pipeline;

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
use serde_json::{Value, json};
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

