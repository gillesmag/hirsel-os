// Native Flatland Compositor Renderer for Hirsel `ui@1` Declarative UI Trees.
//
// Walks the exact same `UiNode` JSON tree that `hirsel-ui.js` renders in the browser/Figments DOM,
// painting directly onto a compositor-owned `CpuSurface` with FreeType-baked Host Grotesk &
// Fragment Mono fonts and the active OKLCH `RoomPalette`.
//
// Emits:
//   - `UiHitBox`es in screen coordinates for buttons, inputs, toggles, sliders, and pane chrome
//   - `SurfaceSlot`s in screen coordinates so `main.rs` mounts real isolated Chromium `Frame`s
//     wherever `ui.surface("browser", id, url)` appears in the tree.

use crate::instances::{InstanceRegistry, LayoutRect, UiInstance};
use crate::painter::{Canvas, RoomPalette, palette_for};
use crate::ui_fonts::{FONT_MONO, FONT_TITLE, FONT_UI};
use serde_json::Value;

#[derive(Clone, Debug)]
pub enum UiHitKind {
    Button { action: String },
    Input { field: String, action: String },
    Toggle { action: String, next_checked: bool },
    Slider { action: String, min: u64, max: u64 },
    ToggleFloat,
    MoveToFigments,
    CloseInstance,
}

#[derive(Clone, Debug)]
pub struct UiHitBox {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub instance_id: String,
    pub kind: UiHitKind,
}

impl UiHitBox {
    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x as f32
            && px < (self.x + self.w) as f32
            && py >= self.y as f32
            && py < (self.y + self.h) as f32
    }
}

#[derive(Clone, Debug)]
pub struct SurfaceSlot {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub kind: String,
    pub surface_id: String,
    pub url: String,
}

pub struct PaintPaneOutput {
    pub hitboxes: Vec<UiHitBox>,
    pub surfaces: Vec<SurfaceSlot>,
}

fn tone_colors(pal: &RoomPalette, tone: &str) -> ([u8; 4], [u8; 4]) {
    match tone {
        "primary" | "cobalt" => (pal.cobalt, pal.cobalt_tint),
        "sap" | "ok" | "success" => (pal.sap, pal.sap_tint),
        "danger" | "vermilion" | "error" => (pal.vermilion, pal.vermilion_tint),
        "warn" | "ochre" | "amber" => (pal.ochre, pal.ochre_tint),
        _ => (pal.ink2, pal.raised),
    }
}

fn is_expanding(node: &Value) -> bool {
    match node.get("t").and_then(|v| v.as_str()).unwrap_or("") {
        "surface" | "spacer" | "scroll" => true,
        "vstack" => node
            .get("children")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().any(is_expanding))
            .unwrap_or(false),
        "card" | "box" => node.get("child").map(is_expanding).unwrap_or(false),
        _ => false,
    }
}

fn measure_height(node: &Value, registry: &InstanceRegistry, depth: usize) -> usize {
    if depth > 6 {
        return 24;
    }
    let t = node.get("t").and_then(|v| v.as_str()).unwrap_or("");
    match t {
        "text" => {
            let style = node.get("style").and_then(|v| v.as_str()).unwrap_or("ink");
            if style == "title" { 24 } else { 18 }
        }
        "badge" => 22,
        "meter" => 32,
        "divider" => 8,
        "spacer" => 12,
        "button" | "input" | "toggle" => 28,
        "slider" => 36,
        "surface" => 120,
        "table" => {
            let rows = node
                .get("rows")
                .and_then(|v| v.as_array())
                .map(|a| a.len())
                .unwrap_or(0);
            26 + rows * 22 + 8
        }
        "vstack" => {
            let gap = node.get("gap").and_then(|v| v.as_u64()).unwrap_or(8) as usize;
            let Some(children) = node.get("children").and_then(|v| v.as_array()) else {
                return 0;
            };
            if children.is_empty() {
                return 0;
            }
            let sum: usize = children
                .iter()
                .map(|c| measure_height(c, registry, depth + 1))
                .sum();
            sum + gap * children.len().saturating_sub(1)
        }
        "hstack" => {
            let Some(children) = node.get("children").and_then(|v| v.as_array()) else {
                return 0;
            };
            children
                .iter()
                .map(|c| measure_height(c, registry, depth + 1))
                .max()
                .unwrap_or(28)
        }
        "scroll" => {
            let Some(children) = node.get("children").and_then(|v| v.as_array()) else {
                return 0;
            };
            let sum: usize = children
                .iter()
                .map(|c| measure_height(c, registry, depth + 1))
                .sum();
            sum + 8 * children.len().saturating_sub(1)
        }
        "box" => {
            let pad = node.get("pad").and_then(|v| v.as_u64()).unwrap_or(10) as usize;
            let inner = node
                .get("child")
                .map(|c| measure_height(c, registry, depth + 1))
                .unwrap_or(0);
            inner + pad * 2
        }
        "card" => {
            let inner = node
                .get("child")
                .map(|c| measure_height(c, registry, depth + 1))
                .unwrap_or(0);
            36 + inner + 16
        }
        "mount" => {
            let id = node.get("id").and_then(|v| v.as_str()).unwrap_or("");
            if let Some(target) = registry.get(id)
                && let Some(tree) = &target.ui_tree
            {
                return measure_height(tree, registry, depth + 1);
            }
            28
        }
        _ => 24,
    }
}

struct RenderCtx<'a> {
    origin_x: i32,
    origin_y: i32,
    pal: RoomPalette,
    inst: &'a UiInstance,
    registry: &'a InstanceRegistry,
    hitboxes: Vec<UiHitBox>,
    surfaces: Vec<SurfaceSlot>,
}

impl<'a> RenderCtx<'a> {
    fn render_node(
        &mut self,
        c: &mut Canvas<'_>,
        node: &Value,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        depth: usize,
    ) {
        if w < 8 || h < 8 || depth > 8 {
            return;
        }
        let t = node.get("t").and_then(|v| v.as_str()).unwrap_or("");
        match t {
            "text" => {
                let text = node.get("text").and_then(|v| v.as_str()).unwrap_or("");
                let style = node.get("style").and_then(|v| v.as_str()).unwrap_or("ink");
                let (font, color) = match style {
                    "title" => (&FONT_TITLE, self.pal.ink),
                    "mono" => (&FONT_MONO, self.pal.ink),
                    "muted" | "ink2" => (&FONT_UI, self.pal.ink2),
                    "cobalt" => (&FONT_UI, self.pal.cobalt),
                    "sap" => (&FONT_UI, self.pal.sap),
                    "vermilion" | "danger" => (&FONT_UI, self.pal.vermilion),
                    "ochre" => (&FONT_UI, self.pal.ochre),
                    _ => (&FONT_UI, self.pal.ink),
                };
                c.draw_text_cy(font, x as i32, y, h.min(28), (x + w) as i32, text, color);
            }
            "badge" => {
                let label = node.get("label").and_then(|v| v.as_str()).unwrap_or("");
                let tone = node.get("tone").and_then(|v| v.as_str()).unwrap_or("cobalt");
                let (fg, bg) = tone_colors(&self.pal, tone);
                let tw = FONT_MONO.measure_width(label).max(16) as usize;
                let bw = (tw + 18).min(w);
                let bh = 22usize.min(h);
                let by = y + (h.saturating_sub(bh)) / 2;
                c.fill_rounded_rect(x, by, bw, bh, 11.0, bg);
                c.stroke_rounded_rect(x, by, bw, bh, 11.0, 1.0, fg);
                c.draw_text_center(&FONT_MONO, x, by, bw, bh, label, fg);
            }
            "meter" => {
                let label = node.get("label").and_then(|v| v.as_str()).unwrap_or("");
                let pct = node.get("pct").and_then(|v| v.as_u64()).unwrap_or(0).min(100);
                let tone = node.get("tone").and_then(|v| v.as_str()).unwrap_or("sap");
                let (fg, _) = tone_colors(&self.pal, tone);
                let pct_txt = format!("{pct}%");
                let pct_w = FONT_MONO.measure_width(&pct_txt) as usize + 6;
                c.draw_text_cy(
                    &FONT_UI,
                    x as i32,
                    y,
                    18,
                    (x + w.saturating_sub(pct_w)) as i32,
                    label,
                    self.pal.ink2,
                );
                c.draw_text_cy(
                    &FONT_MONO,
                    (x + w.saturating_sub(pct_w)) as i32,
                    y,
                    18,
                    (x + w) as i32,
                    &pct_txt,
                    fg,
                );
                let bar_y = y + 22;
                let bar_h = 10usize.min(h.saturating_sub(22));
                if bar_h >= 4 {
                    c.fill_rounded_rect(x, bar_y, w, bar_h, 5.0, self.pal.sunk);
                    let fill_w = ((w as u64 * pct) / 100) as usize;
                    if fill_w >= 4 {
                        c.fill_rounded_rect(x, bar_y, fill_w, bar_h, 5.0, fg);
                    }
                    c.stroke_rounded_rect(x, bar_y, w, bar_h, 5.0, 1.0, self.pal.line);
                }
            }
            "divider" => {
                let ly = y + h / 2;
                c.fill_rect(x, ly, w, 1, self.pal.line);
            }
            "spacer" => {}
            "button" => {
                let label = node.get("label").and_then(|v| v.as_str()).unwrap_or("Button");
                let action = node
                    .get("action")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let tone = node.get("tone").and_then(|v| v.as_str()).unwrap_or("default");
                let bh = 30usize.min(h);
                let by = y + (h.saturating_sub(bh)) / 2;
                let (bg, border, fg) = match tone {
                    "primary" | "cobalt" => (self.pal.cobalt, self.pal.cobalt, self.pal.ground),
                    "danger" | "vermilion" => {
                        (self.pal.vermilion_tint, self.pal.vermilion, self.pal.vermilion)
                    }
                    "sap" => (self.pal.sap_tint, self.pal.sap, self.pal.sap),
                    _ => (self.pal.raised, self.pal.line_strong, self.pal.ink),
                };
                c.fill_rounded_rect(x, by, w, bh, 8.0, bg);
                c.stroke_rounded_rect(x, by, w, bh, 8.0, 1.0, border);
                c.draw_text_center(&FONT_UI, x, by, w, bh, label, fg);
                self.hitboxes.push(UiHitBox {
                    x: self.origin_x + x as i32,
                    y: self.origin_y + by as i32,
                    w: w as i32,
                    h: bh as i32,
                    instance_id: self.inst.id.clone(),
                    kind: UiHitKind::Button { action },
                });
            }
            "input" => {
                let field = node
                    .get("field")
                    .and_then(|v| v.as_str())
                    .unwrap_or("input")
                    .to_string();
                let action = node
                    .get("action")
                    .and_then(|v| v.as_str())
                    .unwrap_or("submit")
                    .to_string();
                let placeholder = node.get("placeholder").and_then(|v| v.as_str()).unwrap_or("");
                let node_val = node.get("value").and_then(|v| v.as_str()).unwrap_or("");
                let draft = self
                    .inst
                    .input_drafts
                    .get(&field)
                    .map(|s| s.as_str())
                    .unwrap_or(node_val);
                let is_focused = self.inst.focused_field.as_deref() == Some(field.as_str());
                let ih = 30usize.min(h);
                let iy = y + (h.saturating_sub(ih)) / 2;
                c.fill_rounded_rect(x, iy, w, ih, 8.0, self.pal.sunk);
                c.stroke_rounded_rect(
                    x,
                    iy,
                    w,
                    ih,
                    8.0,
                    if is_focused { 1.5 } else { 1.0 },
                    if is_focused { self.pal.cobalt } else { self.pal.line_strong },
                );
                let (shown, color) = if draft.is_empty() {
                    (placeholder, self.pal.ink3)
                } else {
                    (draft, self.pal.ink)
                };
                let end_x = c.draw_text_cy(
                    &FONT_MONO,
                    (x + 10) as i32,
                    iy,
                    ih,
                    (x + w.saturating_sub(12)) as i32,
                    shown,
                    color,
                );
                if is_focused {
                    let cx = (end_x.max((x + 10) as i32) as usize).min(x + w.saturating_sub(8));
                    c.fill_rect(cx, iy + 6, 2, ih.saturating_sub(12), self.pal.cobalt);
                }
                self.hitboxes.push(UiHitBox {
                    x: self.origin_x + x as i32,
                    y: self.origin_y + iy as i32,
                    w: w as i32,
                    h: ih as i32,
                    instance_id: self.inst.id.clone(),
                    kind: UiHitKind::Input { field, action },
                });
            }
            "toggle" => {
                let label = node.get("label").and_then(|v| v.as_str()).unwrap_or("");
                let checked = node.get("checked").and_then(|v| v.as_bool()).unwrap_or(false);
                let action = node
                    .get("action")
                    .and_then(|v| v.as_str())
                    .unwrap_or("toggle")
                    .to_string();
                let th = 22usize.min(h);
                let tw = 40usize.min(w);
                let ty = y + (h.saturating_sub(th)) / 2;
                let track_bg = if checked { self.pal.cobalt } else { self.pal.sunk };
                c.fill_rounded_rect(x, ty, tw, th, (th as f32) * 0.5, track_bg);
                c.stroke_rounded_rect(x, ty, tw, th, (th as f32) * 0.5, 1.0, self.pal.line_strong);
                let knob_r = (th as f32 * 0.36).max(4.0);
                let knob_cx = if checked {
                    (x + tw) as f32 - th as f32 * 0.5
                } else {
                    x as f32 + th as f32 * 0.5
                };
                c.fill_circle(knob_cx, ty as f32 + th as f32 * 0.5, knob_r, self.pal.paper);
                if w > tw + 10 {
                    c.draw_text_cy(
                        &FONT_UI,
                        (x + tw + 10) as i32,
                        y,
                        h.min(30),
                        (x + w) as i32,
                        label,
                        self.pal.ink,
                    );
                }
                self.hitboxes.push(UiHitBox {
                    x: self.origin_x + x as i32,
                    y: self.origin_y + y as i32,
                    w: w as i32,
                    h: h.min(32) as i32,
                    instance_id: self.inst.id.clone(),
                    kind: UiHitKind::Toggle {
                        action,
                        next_checked: !checked,
                    },
                });
            }
            "slider" => {
                let label = node.get("label").and_then(|v| v.as_str()).unwrap_or("");
                let min_v = node.get("min").and_then(|v| v.as_u64()).unwrap_or(0);
                let max_v = node
                    .get("max")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(100)
                    .max(min_v + 1);
                let val = node
                    .get("value")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(min_v)
                    .clamp(min_v, max_v);
                let action = node
                    .get("action")
                    .and_then(|v| v.as_str())
                    .unwrap_or("slide")
                    .to_string();
                let txt = format!("{label}: {val}");
                c.draw_text_cy(&FONT_UI, x as i32, y, 18, (x + w) as i32, &txt, self.pal.ink2);
                let ty = y + 24;
                c.fill_rounded_rect(x, ty, w, 8, 4.0, self.pal.sunk);
                let ratio = (val - min_v) as f32 / (max_v - min_v) as f32;
                let fill_w = (w as f32 * ratio) as usize;
                if fill_w >= 4 {
                    c.fill_rounded_rect(x, ty, fill_w, 8, 4.0, self.pal.cobalt);
                }
                c.fill_circle((x + fill_w) as f32, (ty + 4) as f32, 6.5, self.pal.ink);
                self.hitboxes.push(UiHitBox {
                    x: self.origin_x + x as i32,
                    y: self.origin_y + (ty.saturating_sub(6)) as i32,
                    w: w as i32,
                    h: 22,
                    instance_id: self.inst.id.clone(),
                    kind: UiHitKind::Slider {
                        action,
                        min: min_v,
                        max: max_v,
                    },
                });
            }
            "table" => {
                let headers = node
                    .get("headers")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                let rows = node
                    .get("rows")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                let cols = headers.len().max(1);
                let col_w = w / cols;
                c.fill_rounded_rect(x, y, w, h, 8.0, self.pal.sunk);
                c.stroke_rounded_rect(x, y, w, h, 8.0, 1.0, self.pal.line);
                // Header row
                let hdr_h = 24usize.min(h);
                for (ci, hdr) in headers.iter().enumerate() {
                    let s = hdr.as_str().unwrap_or("");
                    let cx = x + ci * col_w + 8;
                    c.draw_text_cy(
                        &FONT_UI,
                        cx as i32,
                        y,
                        hdr_h,
                        (x + (ci + 1) * col_w - 4) as i32,
                        s,
                        self.pal.ink3,
                    );
                }
                if h > hdr_h + 2 {
                    c.fill_rect(x + 1, y + hdr_h, w.saturating_sub(2), 1, self.pal.line);
                }
                let mut ry = y + hdr_h + 2;
                for row in &rows {
                    if ry + 18 > y + h {
                        break;
                    }
                    if let Some(cells) = row.as_array() {
                        for (ci, cell) in cells.iter().take(cols).enumerate() {
                            let s = cell.as_str().unwrap_or("");
                            let cx = x + ci * col_w + 8;
                            c.draw_text_cy(
                                &FONT_MONO,
                                cx as i32,
                                ry,
                                20,
                                (x + (ci + 1) * col_w - 4) as i32,
                                s,
                                if ci == 0 { self.pal.ink2 } else { self.pal.ink },
                            );
                        }
                    }
                    ry += 22;
                }
            }
            "surface" => {
                let kind = node
                    .get("kind")
                    .and_then(|v| v.as_str())
                    .unwrap_or("browser")
                    .to_string();
                let raw_surface_id = node
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&self.inst.id);
                // Scope surface ID strictly to owning window ID so untrusted units cannot collide
                let surface_id = format!("{}::{}", self.inst.id, raw_surface_id);
                let url = node
                    .get("url")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                c.fill_rounded_rect(x, y, w, h, 8.0, self.pal.sunk);
                c.stroke_rounded_rect(x, y, w, h, 8.0, 1.0, self.pal.cobalt);
                let label = format!("● {kind} surface · {url}");
                c.draw_text_cy(
                    &FONT_MONO,
                    (x + 12) as i32,
                    y + 8,
                    20,
                    (x + w.saturating_sub(12)) as i32,
                    &label,
                    self.pal.ink2,
                );
                self.surfaces.push(SurfaceSlot {
                    x: self.origin_x + x as i32,
                    y: self.origin_y + y as i32,
                    w: w as i32,
                    h: h as i32,
                    kind,
                    surface_id,
                    url,
                });
            }
            "mount" => {
                let target_id = node.get("id").and_then(|v| v.as_str()).unwrap_or("");
                if let Some(target_inst) = self.registry.get(target_id)
                    && let Some(tree) = &target_inst.ui_tree
                {
                    let mut child_ctx = RenderCtx {
                        origin_x: self.origin_x,
                        origin_y: self.origin_y,
                        pal: self.pal,
                        inst: target_inst,
                        registry: self.registry,
                        hitboxes: Vec::new(),
                        surfaces: Vec::new(),
                    };
                    child_ctx.render_node(c, tree, x, y, w, h, depth + 1);
                    self.hitboxes.extend(child_ctx.hitboxes);
                    self.surfaces.extend(child_ctx.surfaces);
                } else {
                    let msg = format!("(unmounted: {target_id})");
                    c.draw_text_cy(&FONT_MONO, x as i32, y, h.min(24), (x + w) as i32, &msg, self.pal.ink3);
                }
            }
            "box" => {
                let tone = node.get("tone").and_then(|v| v.as_str()).unwrap_or("default");
                let pad = node.get("pad").and_then(|v| v.as_u64()).unwrap_or(10) as usize;
                let (border, bg) = if tone == "default" {
                    (self.pal.line, self.pal.raised)
                } else {
                    tone_colors(&self.pal, tone)
                };
                c.fill_rounded_rect(x, y, w, h, 10.0, bg);
                c.stroke_rounded_rect(x, y, w, h, 10.0, 1.0, border);
                if let Some(child) = node.get("child")
                    && w > pad * 2
                    && h > pad * 2
                {
                    self.render_node(c, child, x + pad, y + pad, w - pad * 2, h - pad * 2, depth + 1);
                }
            }
            "card" => {
                let title = node.get("title").and_then(|v| v.as_str()).unwrap_or("");
                let tone = node.get("tone").and_then(|v| v.as_str()).unwrap_or("cobalt");
                let (accent, _) = tone_colors(&self.pal, tone);
                c.fill_rounded_rect(x, y, w, h, 10.0, self.pal.paper);
                c.stroke_rounded_rect(x, y, w, h, 10.0, 1.0, self.pal.line_strong);
                // Card header with status dot
                let chdr = 26usize.min(h);
                c.fill_circle((x + 14) as f32, (y + chdr / 2) as f32, 3.8, accent);
                c.draw_text_cy(
                    &FONT_TITLE,
                    (x + 24) as i32,
                    y,
                    chdr,
                    (x + w.saturating_sub(10)) as i32,
                    title,
                    self.pal.ink,
                );
                if h > chdr + 2 {
                    c.fill_rect(x + 10, y + chdr, w.saturating_sub(20), 1, self.pal.line);
                }
                if let Some(child) = node.get("child")
                    && w > 20
                    && h > chdr + 12
                {
                    self.render_node(c, child, x + 10, y + chdr + 6, w - 20, h - chdr - 12, depth + 1);
                }
            }
            "vstack" | "scroll" => {
                let raw_gap = node.get("gap").and_then(|v| v.as_u64()).unwrap_or(8) as usize;
                let Some(children) = node.get("children").and_then(|v| v.as_array()) else {
                    return;
                };
                if children.is_empty() {
                    return;
                }
                let raw_fixed: usize = children
                    .iter()
                    .filter(|ch| !is_expanding(ch))
                    .map(|ch| measure_height(ch, self.registry, depth + 1))
                    .sum();
                let gap = if raw_fixed + raw_gap * children.len().saturating_sub(1) > h {
                    4usize.min(raw_gap)
                } else {
                    raw_gap
                };
                let total_gap = gap * children.len().saturating_sub(1);
                let mut fixed_sum = 0usize;
                let mut exp_count = 0usize;
                let heights: Vec<(usize, bool)> = children
                    .iter()
                    .map(|ch| {
                        let exp = is_expanding(ch);
                        let mh = measure_height(ch, self.registry, depth + 1);
                        if exp {
                            exp_count += 1;
                        } else {
                            fixed_sum += mh;
                        }
                        (mh, exp)
                    })
                    .collect();
                let flex_h = if exp_count > 0 {
                    h.saturating_sub(fixed_sum + total_gap) / exp_count
                } else {
                    0
                };
                let scale_down = exp_count == 0 && fixed_sum + total_gap > h && fixed_sum > 0;
                let avail_for_fixed = h.saturating_sub(total_gap);
                let mut cy = y;
                for (ch, (mh, exp)) in children.iter().zip(heights.into_iter()) {
                    let rem = (y + h).saturating_sub(cy);
                    if rem < 8 {
                        break;
                    }
                    let ch_h = if exp {
                        flex_h.max(48).min(rem)
                    } else if scale_down {
                        ((mh * avail_for_fixed) / fixed_sum).max(16).min(rem)
                    } else {
                        mh.min(rem)
                    };
                    self.render_node(c, ch, x, cy, w, ch_h, depth + 1);
                    cy += ch_h + gap;
                }
            }
            "hstack" => {
                let gap = node.get("gap").and_then(|v| v.as_u64()).unwrap_or(8) as usize;
                let Some(children) = node.get("children").and_then(|v| v.as_array()) else {
                    return;
                };
                if children.is_empty() {
                    return;
                }
                let total_gap = gap * children.len().saturating_sub(1);
                let avail_w = w.saturating_sub(total_gap);
                // Give `input` nodes extra weight (3x) and buttons/badges compact weight (1x)
                let weights: Vec<usize> = children
                    .iter()
                    .map(|ch| match ch.get("t").and_then(|v| v.as_str()).unwrap_or("") {
                        "input" | "surface" | "spacer" => 4,
                        _ => 1,
                    })
                    .collect();
                let w_sum: usize = weights.iter().sum::<usize>().max(1);
                let mut cx = x;
                for (idx, (ch, wt)) in children.iter().zip(weights.into_iter()).enumerate() {
                    let cw = if idx + 1 == children.len() {
                        (x + w).saturating_sub(cx)
                    } else {
                        (avail_w * wt) / w_sum
                    };
                    if cw >= 8 {
                        self.render_node(c, ch, cx, y, cw, h, depth + 1);
                    }
                    cx += cw + gap;
                }
            }
            _ => {}
        }
    }
}

/// Paint a Flatland native `UiInstance` pane onto its `CpuSurface`, including pane chrome
/// (`id`, `→ Figments` button, `×` close button) and its full declarative `ui@1` tree.
pub fn paint_instance_pane(
    c: &mut Canvas<'_>,
    pane_rect: LayoutRect,
    inst: &UiInstance,
    registry: &InstanceRegistry,
    focused: bool,
    theme: &str,
) -> PaintPaneOutput {
    let pal = palette_for(theme);
    let w = c.width;
    let h = c.height;

    c.fill_rect(0, 0, w, h, pal.ground);
    c.fill_rounded_rect(0, 0, w, h, 10.0, pal.paper);
    c.stroke_rounded_rect(
        0,
        0,
        w,
        h,
        10.0,
        if focused { 1.5 } else { 1.0 },
        if focused { pal.cobalt } else { pal.line_strong },
    );

    // ── Pane Title Bar (26px) ──
    let hdr_h = 26usize.min(h);
    let can_dock_canvas = !inst
        .ui_tree
        .as_ref()
        .map(crate::instances::ui_tree_contains_surface)
        .unwrap_or(false)
        && inst.unit != "browser";
    c.fill_rect(1, hdr_h.saturating_sub(1), w.saturating_sub(2), 1, pal.line);
    c.fill_circle(14.0, (hdr_h / 2) as f32, 3.8, if focused { pal.cobalt } else { pal.sap });
    let mode_tag = if inst.wm_floating { "float" } else { "tile" };
    let header_title = format!("{}  ·  {}  [{}]", inst.id, inst.unit, mode_tag);
    let close_w = 24usize;
    let float_w = 48usize;
    let move_w = if can_dock_canvas { 78usize } else { 0usize };
    let close_x = w.saturating_sub(close_w + 6);
    let float_x = close_x.saturating_sub(float_w + 5);
    let move_x = if can_dock_canvas {
        float_x.saturating_sub(move_w + 5)
    } else {
        float_x
    };
    c.draw_text_cy(
        &FONT_MONO,
        24,
        0,
        hdr_h,
        move_x.saturating_sub(8) as i32,
        &header_title,
        pal.ink,
    );

    // Move to Figments button (only for host-rendered ui@1 units, never isolated browser surfaces!)
    if can_dock_canvas && move_x > 80 && hdr_h >= 22 {
        let by = (hdr_h - 20) / 2;
        c.fill_rounded_rect(move_x, by, move_w, 20, 6.0, pal.raised);
        c.stroke_rounded_rect(move_x, by, move_w, 20, 6.0, 1.0, pal.line_strong);
        c.draw_text_center(&FONT_MONO, move_x, by, move_w, 20, "-> Canvas", pal.ink2);
    }

    // Float / Tile toggle button
    if float_x > 60 && hdr_h >= 22 {
        let by = (hdr_h - 20) / 2;
        let (fbg, fbd, ffg, flbl) = if inst.wm_floating {
            (pal.cobalt_tint, pal.cobalt, pal.cobalt, "Tile")
        } else {
            (pal.raised, pal.line_strong, pal.ink2, "Float")
        };
        c.fill_rounded_rect(float_x, by, float_w, 20, 6.0, fbg);
        c.stroke_rounded_rect(float_x, by, float_w, 20, 6.0, 1.0, fbd);
        c.draw_text_center(&FONT_MONO, float_x, by, float_w, 20, flbl, ffg);
    }

    // Close button
    if close_x > 40 && hdr_h >= 22 {
        let by = (hdr_h - 20) / 2;
        c.fill_rounded_rect(close_x, by, close_w, 20, 6.0, pal.vermilion_tint);
        c.stroke_rounded_rect(close_x, by, close_w, 20, 6.0, 1.0, pal.vermilion);
        c.draw_text_center(&FONT_MONO, close_x, by, close_w, 20, "x", pal.vermilion);
    }

    let mut rctx = RenderCtx {
        origin_x: pane_rect.x,
        origin_y: pane_rect.y,
        pal,
        inst,
        registry,
        hitboxes: Vec::new(),
        surfaces: Vec::new(),
    };

    if can_dock_canvas && move_x > 80 && hdr_h >= 22 {
        rctx.hitboxes.push(UiHitBox {
            x: pane_rect.x + move_x as i32,
            y: pane_rect.y + ((hdr_h - 20) / 2) as i32,
            w: move_w as i32,
            h: 20,
            instance_id: inst.id.clone(),
            kind: UiHitKind::MoveToFigments,
        });
    }
    if float_x > 60 && hdr_h >= 22 {
        rctx.hitboxes.push(UiHitBox {
            x: pane_rect.x + float_x as i32,
            y: pane_rect.y + ((hdr_h - 20) / 2) as i32,
            w: float_w as i32,
            h: 20,
            instance_id: inst.id.clone(),
            kind: UiHitKind::ToggleFloat,
        });
    }
    if close_x > 40 && hdr_h >= 22 {
        rctx.hitboxes.push(UiHitBox {
            x: pane_rect.x + close_x as i32,
            y: pane_rect.y + ((hdr_h - 20) / 2) as i32,
            w: close_w as i32,
            h: 20,
            instance_id: inst.id.clone(),
            kind: UiHitKind::CloseInstance,
        });
    }

    let pad = 6usize;
    if let Some(tree) = &inst.ui_tree {
        if w > pad * 2 && h > hdr_h + pad * 2 {
            rctx.render_node(
                c,
                tree,
                pad,
                hdr_h + pad,
                w - pad * 2,
                h - hdr_h - pad * 2,
                0,
            );
        }
    } else {
        c.draw_text_cy(
            &FONT_MONO,
            pad as i32,
            hdr_h + pad,
            24,
            w.saturating_sub(pad) as i32,
            "(unit produced no ui.render tree)",
            pal.ink3,
        );
    }

    PaintPaneOutput {
        hitboxes: rctx.hitboxes,
        surfaces: rctx.surfaces,
    }
}
