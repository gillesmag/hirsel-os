mod builtins;

pub use builtins::{BUILTIN_SYSTEM_UNITS, BUILTIN_WM_HIRSEL};

// Unified Hirsel Unit Instance Runtime, State Persistence, and Built-in `ui@1` System Units.
//
// Collapses apps, applets, browser panes, activity monitor, and the window manager into one
// abstraction:
//   - Unit: compiled Hirsel program in `/data/units/<name>.hirsel` (cached 0ms in `hirsel-eval`)
//   - Instance: `<unit>#<n>` with isolated persisted state in `/data/state/<safe_id>.json`
//     and a pluggable `RenderTarget` (`Flatland` native compositor or `Figments` browser DOM).

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::io::Write;
use std::path::Path;

pub const INSTANCES_FILE: &str = "/data/instances.json";
pub const STATE_DIR: &str = "/data/state";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RenderTarget {
    Flatland,
    Figments,
}

impl RenderTarget {
    pub fn as_str(self) -> &'static str {
        match self {
            RenderTarget::Flatland => "flatland",
            RenderTarget::Figments => "figments",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "flatland" | "native" | "desktop" | "wm" => Some(RenderTarget::Flatland),
            "figments" | "canvas" | "browser" | "dom" => Some(RenderTarget::Figments),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct UiInstance {
    pub id: String,
    pub unit: String,
    #[serde(default)]
    pub args: String,
    pub target: RenderTarget,
    #[serde(default)]
    pub wm_floating: bool,
    #[serde(default)]
    pub workspace: u64,
    #[serde(default)]
    pub state: Map<String, Value>,
    #[serde(default)]
    pub ui_tree: Option<Value>,
    #[serde(default = "default_x")]
    pub x: i32,
    #[serde(default = "default_y")]
    pub y: i32,
    #[serde(default = "default_w")]
    pub w: u32,
    #[serde(default = "default_h")]
    pub h: u32,
    #[serde(default)]
    pub rev: u64,
    #[serde(default)]
    pub runs: u64,
    #[serde(skip)]
    pub focused_field: Option<String>,
    #[serde(skip)]
    pub focused_action: Option<String>,
    #[serde(skip)]
    pub input_drafts: HashMap<String, String>,
}

/// Recursively checks whether a declarative `ui@1` tree contains an embedded foreign `surface`
/// (e.g., an isolated Chromium WebEngine browser frame). Units containing browser surfaces
/// must stay in native Flatland and never downgrade into a Figments DOM iframe.
pub fn ui_tree_contains_surface(node: &Value) -> bool {
    if node.get("t").and_then(|v| v.as_str()) == Some("surface") {
        return true;
    }
    if let Some(child) = node.get("child") {
        if ui_tree_contains_surface(child) {
            return true;
        }
    }
    if let Some(children) = node.get("children").and_then(|v| v.as_array()) {
        for ch in children {
            if ui_tree_contains_surface(ch) {
                return true;
            }
        }
    }
    false
}

fn default_x() -> i32 {
    80
}
fn default_y() -> i32 {
    80
}
fn default_w() -> u32 {
    360
}
fn default_h() -> u32 {
    260
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct PersistedRegistry {
    #[serde(default)]
    next_seq: HashMap<String, u64>,
    #[serde(default)]
    instances: Vec<UiInstance>,
}

#[derive(Clone, Debug, Default)]
pub struct InstanceRegistry {
    pub next_seq: HashMap<String, u64>,
    pub instances: Vec<UiInstance>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayoutRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl LayoutRect {
    pub fn from_json(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        let x = i32::try_from(obj.get("x")?.as_i64()?).ok()?;
        let y = i32::try_from(obj.get("y")?.as_i64()?).ok()?;
        let w = i32::try_from(obj.get("w")?.as_i64()?).ok()?;
        let h = i32::try_from(obj.get("h")?.as_i64()?).ok()?;
        Some(Self { x, y, w, h })
    }

    pub fn is_valid_in(&self, screen_w: i32, screen_h: i32, top_bar_h: i32) -> bool {
        let x = self.x as i64;
        let y = self.y as i64;
        let w = self.w as i64;
        let h = self.h as i64;
        w >= 64
            && h >= 64
            && x >= 0
            && y >= top_bar_h as i64
            && x + w <= screen_w as i64
            && y + h <= screen_h as i64
    }

    pub fn overlaps(&self, other: &Self) -> bool {
        let ax1 = self.x as i64;
        let ay1 = self.y as i64;
        let ax2 = ax1 + self.w as i64;
        let ay2 = ay1 + self.h as i64;
        let bx1 = other.x as i64;
        let by1 = other.y as i64;
        let bx2 = bx1 + other.w as i64;
        let by2 = by1 + other.h as i64;
        ax1 < bx2 && ax2 > bx1 && ay1 < by2 && ay2 > by1
    }
}

#[derive(Clone, Debug)]
pub struct WmLayoutPlan {
    pub capture_allowed: bool,
    pub focused: String,
    pub top_badge: String,
    pub figments: Option<LayoutRect>,
    pub vm_dev: Option<LayoutRect>,
    pub activity: Option<LayoutRect>,
    pub web: Option<LayoutRect>,
    pub panes: Vec<(String, LayoutRect)>,
}

impl WmLayoutPlan {
    pub fn from_json(v: &Value) -> Result<Self> {
        let obj = v.as_object().context("wm output must be a JSON object")?;
        let capture_allowed = obj
            .get("capture_allowed")
            .and_then(|x| x.as_bool())
            .context("wm output missing boolean `capture_allowed`")?;
        let focused = obj
            .get("focused")
            .and_then(|x| x.as_str())
            .context("wm output missing string `focused`")?
            .to_string();
        let top_badge = obj
            .get("top_badge")
            .and_then(|x| x.as_str())
            .unwrap_or("wm@hirsel")
            .to_string();
        let figments = obj.get("figments").and_then(LayoutRect::from_json);
        let vm_dev = obj.get("vm_dev").and_then(LayoutRect::from_json);
        let activity = obj.get("activity").and_then(LayoutRect::from_json);
        let web = obj.get("web").and_then(LayoutRect::from_json);
        let mut panes = Vec::new();
        if let Some(arr) = obj.get("panes").and_then(|x| x.as_array()) {
            for item in arr {
                let id = item
                    .get("id")
                    .and_then(|x| x.as_str())
                    .context("wm pane entry missing `id`")?;
                let rect = LayoutRect::from_json(item)
                    .with_context(|| format!("wm pane `{id}` has invalid rect"))?;
                panes.push((id.to_string(), rect));
            }
        }
        Ok(Self {
            capture_allowed,
            focused,
            top_badge,
            figments,
            vm_dev,
            activity,
            web,
            panes,
        })
    }

    pub fn validate_normal(
        &self,
        screen_w: i32,
        screen_h: i32,
        top_bar_h: i32,
        expected_panes: &[&str],
    ) -> Result<()> {
        let mut rects: Vec<(&str, LayoutRect)> = Vec::new();
        let fig = self
            .figments
            .context("wm invariant failed: missing `figments` rect")?;
        rects.push(("figments", fig));
        if let Some(r) = self.vm_dev {
            rects.push(("vm_dev", r));
        }
        if let Some(r) = self.activity {
            rects.push(("activity", r));
        }
        if let Some(r) = self.web {
            rects.push(("web", r));
        }
        for exp in expected_panes {
            let found = self
                .panes
                .iter()
                .find(|(id, _)| id == exp)
                .with_context(|| format!("wm invariant failed: missing pane `{exp}`"))?;
            rects.push((found.0.as_str(), found.1));
        }
        // Reject duplicate or unexpected extra panes (exact bijection on tiled panes)
        if self.panes.len() != expected_panes.len() {
            anyhow::bail!(
                "wm invariant failed: pane count mismatch (expected {}, got {})",
                expected_panes.len(),
                self.panes.len()
            );
        }
        for i in 0..self.panes.len() {
            for j in (i + 1)..self.panes.len() {
                if self.panes[i].0 == self.panes[j].0 {
                    anyhow::bail!("wm invariant failed: duplicate pane `{}`", self.panes[i].0);
                }
            }
        }
        for (name, r) in &rects {
            if !r.is_valid_in(screen_w, screen_h, top_bar_h) {
                anyhow::bail!(
                    "wm invariant failed: `{name}` rect ({},{},{}x{}) out of bounds ({}x{}, top_bar={})",
                    r.x,
                    r.y,
                    r.w,
                    r.h,
                    screen_w,
                    screen_h,
                    top_bar_h
                );
            }
        }
        for i in 0..rects.len() {
            for j in (i + 1)..rects.len() {
                if rects[i].1.overlaps(&rects[j].1) {
                    anyhow::bail!(
                        "wm invariant failed: `{}` and `{}` overlap",
                        rects[i].0,
                        rects[j].0
                    );
                }
            }
        }
        Ok(())
    }

    pub fn validate_sas_locked(&self) -> Result<()> {
        if self.capture_allowed {
            anyhow::bail!("wm security invariant failed: `capture_allowed` must be false when sas_active=true");
        }
        if self.focused != "trusted_chrome" {
            anyhow::bail!(
                "wm security invariant failed: `focused` must be `trusted_chrome` when sas_active=true (got `{}`)",
                self.focused
            );
        }
        Ok(())
    }
}

fn safe_state_filename(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn sync_write_file(path: &Path, data: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut f = std::fs::File::create(path)
        .with_context(|| format!("create {}", path.display()))?;
    f.write_all(data)
        .with_context(|| format!("write {}", path.display()))?;
    f.sync_all()
        .with_context(|| format!("sync {}", path.display()))?;
    Ok(())
}

impl InstanceRegistry {
    pub fn load() -> Self {
        let Ok(raw) = std::fs::read_to_string(INSTANCES_FILE) else {
            return Self::default();
        };
        let Ok(mut persisted) = serde_json::from_str::<PersistedRegistry>(&raw) else {
            return Self::default();
        };
        for inst in &mut persisted.instances {
            let state_path = Path::new(STATE_DIR)
                .join(format!("{}.json", safe_state_filename(&inst.id)));
            if let Ok(st_raw) = std::fs::read_to_string(&state_path)
                && let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&st_raw)
            {
                inst.state = map;
            }
        }
        Self {
            next_seq: persisted.next_seq,
            instances: persisted.instances,
        }
    }

    pub fn save(&self) -> Result<()> {
        let persisted = PersistedRegistry {
            next_seq: self.next_seq.clone(),
            instances: self.instances.clone(),
        };
        let data = serde_json::to_vec_pretty(&persisted)?;
        sync_write_file(Path::new(INSTANCES_FILE), &data)?;
        Ok(())
    }

    pub fn save_instance_state(&self, id: &str) -> Result<()> {
        if let Some(inst) = self.get(id) {
            let state_path = Path::new(STATE_DIR)
                .join(format!("{}.json", safe_state_filename(&inst.id)));
            let data = serde_json::to_vec_pretty(&Value::Object(inst.state.clone()))?;
            sync_write_file(&state_path, &data)?;
        }
        Ok(())
    }

    pub fn allocate_id(&mut self, unit: &str) -> String {
        let counter = self.next_seq.entry(unit.to_string()).or_insert(0);
        loop {
            *counter += 1;
            let candidate = format!("{unit}#{}", *counter);
            if !self.instances.iter().any(|i| i.id == candidate) {
                return candidate;
            }
        }
    }

    pub fn find_free_figments_slot(&self, w: u32, h: u32) -> (i32, i32) {
        let mut x = 60i32;
        let mut y = 60i32;
        for _ in 0..48 {
            let collides = self.instances.iter().any(|i| {
                i.target == RenderTarget::Figments
                    && (i.x - x).abs() < (w as i32 - 30)
                    && (i.y - y).abs() < (h as i32 - 30)
            });
            if !collides {
                return (x, y);
            }
            x += w as i32 + 28;
            if x > 920 {
                x = 60;
                y += h as i32 + 28;
            }
        }
        (x, y)
    }

    pub fn spawn(&mut self, unit: &str, args: &str, target: RenderTarget) -> String {
        let id = self.allocate_id(unit);
        let (w, h) = if unit == "browser" {
            (540, 380)
        } else {
            (360, 260)
        };
        let (x, y) = self.find_free_figments_slot(w, h);
        self.instances.push(UiInstance {
            id: id.clone(),
            unit: unit.to_string(),
            args: args.to_string(),
            target,
            wm_floating: false,
            workspace: 0,
            state: Map::new(),
            ui_tree: None,
            x,
            y,
            w,
            h,
            rev: 0,
            runs: 0,
            focused_field: None,
            focused_action: None,
            input_drafts: HashMap::new(),
        });
        let _ = self.save();
        id
    }

    pub fn get(&self, id: &str) -> Option<&UiInstance> {
        self.instances.iter().find(|i| i.id == id)
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut UiInstance> {
        self.instances.iter_mut().find(|i| i.id == id)
    }

    pub fn close(&mut self, id: &str) -> Option<UiInstance> {
        let pos = self.instances.iter().position(|i| i.id == id)?;
        let removed = self.instances.remove(pos);
        let state_path = Path::new(STATE_DIR)
            .join(format!("{}.json", safe_state_filename(&removed.id)));
        let _ = std::fs::remove_file(state_path);
        let _ = self.save();
        Some(removed)
    }

    pub fn move_target(&mut self, id: &str, target: RenderTarget) -> bool {
        let Some(inst) = self.get_mut(id) else {
            return false;
        };
        inst.target = target;
        inst.focused_field = None;
        let _ = self.save();
        true
    }

    pub fn flatland_ids(&self) -> Vec<String> {
        self.instances
            .iter()
            .filter(|i| i.target == RenderTarget::Flatland)
            .map(|i| i.id.clone())
            .collect()
    }

    pub fn ids_for_unit(&self, unit: &str) -> Vec<String> {
        self.instances
            .iter()
            .filter(|i| i.unit == unit)
            .map(|i| i.id.clone())
            .collect()
    }

    pub fn apply_eval_output(
        &mut self,
        id: &str,
        ui_tree: Option<Value>,
        state_updates: &[Value],
    ) {
        if let Some(inst) = self.get_mut(id) {
            inst.runs += 1;
            inst.rev += 1;
            if let Some(tree) = ui_tree {
                inst.ui_tree = Some(tree);
            }
            for upd in state_updates {
                if let Some(k) = upd.get("k").and_then(|v| v.as_str())
                    && let Some(v) = upd.get("v")
                {
                    inst.state.insert(k.to_string(), v.clone());
                }
            }
        }
        let _ = self.save_instance_state(id);
        let _ = self.save();
    }

    pub fn to_json_list(&self) -> Value {
        Value::Array(
            self.instances
                .iter()
                .map(|i| {
                    json!({
                        "id": i.id,
                        "unit": i.unit,
                        "args": i.args,
                        "target": i.target.as_str(),
                        "state": i.state,
                        "ui_tree": i.ui_tree,
                        "x": i.x,
                        "y": i.y,
                        "w": i.w,
                        "h": i.h,
                        "rev": i.rev,
                        "runs": i.runs,
                    })
                })
                .collect(),
        )
    }

    pub fn to_summary_rows(&self) -> Value {
        Value::Array(
            self.instances
                .iter()
                .map(|i| {
                    json!({
                        "id": i.id,
                        "unit": i.unit,
                        "target": i.target.as_str(),
                        "args": i.args,
                        "runs": i.runs,
                        "has_ui": i.ui_tree.is_some(),
                        "state_keys": i.state.len(),
                    })
                })
                .collect(),
        )
    }
}

/// Build the stdin payload for running a `UiInstance` in `hirsel-eval`.
pub fn build_instance_stdin(
    base_stdin: &str,
    inst: &UiInstance,
    event: &str,
    event_field: &str,
    event_value: &str,
    w: u32,
    h: u32,
) -> String {
    let mut header = String::with_capacity(512 + base_stdin.len());
    header.push_str(&format!("ui_instance_id={}\n", inst.id));
    header.push_str(&format!("ui_renderer={}\n", inst.target.as_str()));
    header.push_str(&format!("ui_event={}\n", event.replace('\n', " ")));
    header.push_str(&format!("ui_event_field={}\n", event_field.replace('\n', " ")));
    header.push_str(&format!("ui_event_value={}\n", event_value.replace('\n', " ")));
    header.push_str(&format!("ui_w={w}\n"));
    header.push_str(&format!("ui_h={h}\n"));
    let clean_args = inst.args.replace('\n', " ");
    header.push_str(&format!("args={clean_args}\n"));
    let toks: Vec<&str> = clean_args.split_whitespace().collect();
    header.push_str(&format!("argc={}\n", toks.len()));
    for (i, tok) in toks.iter().enumerate() {
        header.push_str(&format!("arg{i}={tok}\n"));
    }
    for (k, v) in &inst.state {
        let rendered = match v {
            Value::String(s) => s.replace('\n', " "),
            Value::Bool(b) => b.to_string(),
            Value::Number(n) => n.to_string(),
            _ => v.to_string().replace('\n', " "),
        };
        header.push_str(&format!("state_{k}={rendered}\n"));
    }
    header.push_str(base_stdin);
    header
}

/// Build the stdin payload for evaluating the live-editable `wm` Hirsel unit.
#[allow(clippy::too_many_arguments)]
pub fn build_wm_stdin(
    width: u32,
    height: u32,
    top_bar_h: u32,
    split_x_pct: u32,
    split_y_pct: u32,
    focused: &str,
    sas_active: bool,
    room: &str,
    show_dev: bool,
    show_activity: bool,
    show_web: bool,
    flatland_panes: &[String],
) -> String {
    let mut s = String::with_capacity(512);
    s.push_str(&format!("width={width}\n"));
    s.push_str(&format!("height={height}\n"));
    s.push_str(&format!("top_bar_h={top_bar_h}\n"));
    s.push_str(&format!("split_x_pct={split_x_pct}\n"));
    s.push_str(&format!("split_y_pct={split_y_pct}\n"));
    s.push_str(&format!("focused={focused}\n"));
    s.push_str(&format!("sas_active={sas_active}\n"));
    s.push_str(&format!("room={room}\n"));
    s.push_str(&format!("show_dev={show_dev}\n"));
    s.push_str(&format!("show_activity={show_activity}\n"));
    s.push_str(&format!("show_web={show_web}\n"));
    s.push_str(&format!("pane_count={}\n", flatland_panes.len()));
    for (i, id) in flatland_panes.iter().enumerate() {
        s.push_str(&format!("pane{i}={id}\n"));
    }
    s.push_str("---\n{}\n");
    s
}

