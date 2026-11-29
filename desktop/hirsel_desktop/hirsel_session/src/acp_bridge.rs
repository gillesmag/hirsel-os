// Native ACP WebSocket Server (RFC 6455) & Streamable HTTP MCP Server Facade (`acp_bridge.rs`).
//
// Exposes two external harness surfaces on the authenticated Control API (:7780):
//   - `ws://127.0.0.1:7780/_hirsel/acp` (+ `POST /_hirsel/acp/rpc`): full ACP JSON-RPC 2.0 bus
//     multiplexing Codex, Antigravity, and Claude Code via private FIDL `fuchsia.hirsel.acp.Bus`.
//   - `POST /_hirsel/mcp`: standard MCP JSON-RPC 2.0 server exposing Hirsel-OS visual tree,
//     Activity telemetry, `os@1` Hirsel evaluator, live app hot-swap/rollback, `hirsel-sh`,
//     and tiered `TokenBroker` completions with Powerbox/SAS/F8 enforcement.

use serde_json::{Value, json};

/// Minimal RFC 3174 SHA-1 implementation for RFC 6455 WebSocket `Sec-WebSocket-Accept`
/// (zero external crate dependencies).
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

pub fn ws_accept_key(client_key: &str) -> String {
    let mut input = String::with_capacity(client_key.len() + 36);
    input.push_str(client_key.trim());
    input.push_str("258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    crate::vm_client::b64_encode(&sha1(input.as_bytes()))
}

pub fn ws_encode_text_frame(text: &str) -> Vec<u8> {
    let payload = text.as_bytes();
    let mut out = Vec::with_capacity(payload.len() + 10);
    out.push(0x81); // FIN + text frame
    if payload.len() < 126 {
        out.push(payload.len() as u8);
    } else if payload.len() <= 65535 {
        out.push(126);
        out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    } else {
        out.push(127);
        out.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    }
    out.extend_from_slice(payload);
    out
}

pub fn ws_encode_pong(payload: &[u8]) -> Vec<u8> {
    let len = payload.len().min(125);
    let mut out = Vec::with_capacity(len + 2);
    out.push(0x8A); // FIN + pong
    out.push(len as u8);
    out.extend_from_slice(&payload[..len]);
    out
}

pub enum WsFrame {
    Text(String),
    Ping(Vec<u8>),
    Close,
    Ignore,
}

/// Attempts to decode one complete WebSocket frame from `buf`, draining consumed bytes.
pub fn ws_try_decode_frame(buf: &mut Vec<u8>) -> Option<WsFrame> {
    if buf.len() < 2 {
        return None;
    }
    let opcode = buf[0] & 0x0F;
    let masked = (buf[1] & 0x80) != 0;
    let mut len = (buf[1] & 0x7F) as usize;
    let mut pos = 2usize;

    if len == 126 {
        if buf.len() < 4 {
            return None;
        }
        len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
        pos = 4;
    } else if len == 127 {
        if buf.len() < 10 {
            return None;
        }
        len = u64::from_be_bytes([
            buf[2], buf[3], buf[4], buf[5], buf[6], buf[7], buf[8], buf[9],
        ]) as usize;
        pos = 10;
    }

    let mask_len = if masked { 4 } else { 0 };
    if buf.len() < pos + mask_len + len {
        return None;
    }

    let mask = if masked {
        [buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]]
    } else {
        [0; 4]
    };
    pos += mask_len;

    let mut payload = buf[pos..pos + len].to_vec();
    if masked {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i % 4];
        }
    }
    buf.drain(..pos + len);

    match opcode {
        0x1 => Some(WsFrame::Text(String::from_utf8_lossy(&payload).to_string())),
        0x8 => Some(WsFrame::Close),
        0x9 => Some(WsFrame::Ping(payload)),
        _ => Some(WsFrame::Ignore),
    }
}

pub fn mcp_tools_schema() -> Value {
    json!([
        {
            "name": "os_tree",
            "description": "Read the unified Hirsel-OS visual and application state tree (windows, Top Bar pills, Activity rows, Shell prompt, Figments DOM cards & elements). Automatically redacted when F6 SAS is active.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "os_activity",
            "description": "Read real Zircon kernel telemetry (RAM, per-CPU load, process KOIDs/threads/RSS/CPU, Fxfs /data usage) and ACP provider MicroVM status.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "os_app_list",
            "description": "List all running OS apps and Figments applets (live-editable Hirsel apps + read-only verified Places).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "os_app_source",
            "description": "Read the live Hirsel source code and Fxfs revision history of a named OS app or Place.",
            "inputSchema": {
                "type": "object",
                "properties": { "name": { "type": "string", "description": "App name: activity, shell, applet_monitor, os, hirsel-wm, hirsel-board, hirsel-agent" } },
                "required": ["name"]
            }
        },
        {
            "name": "os_app_hotswap",
            "description": "Transactionally type-check and hot-swap live Hirsel source code for an editable OS app (activity, shell, applet_monitor). Enforces Powerbox approval mode and preserves Fxfs rollback history.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "source": { "type": "string" },
                    "note": { "type": "string" }
                },
                "required": ["name", "source"]
            }
        },
        {
            "name": "os_app_rollback",
            "description": "Roll back a live-editable OS app to a previous Fxfs revision.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "rev": { "type": "integer", "description": "Optional revision number; defaults to previous revision." }
                },
                "required": ["name"]
            }
        },
        {
            "name": "os_eval_hirsel",
            "description": "Compile, type-check, and execute a typed Hirsel script using the OS-resident bin/hirsel-eval compiler and os@1 library.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "source": { "type": "string" },
                    "check_only": { "type": "boolean" }
                },
                "required": ["source"]
            }
        },
        {
            "name": "os_shell_exec",
            "description": "Execute a structured hirsel-sh command or pipeline (e.g. `ps | where rss_mb > 0 | sort rss_mb desc | first 5`, `mem`, `apps`, `acp providers`).",
            "inputSchema": {
                "type": "object",
                "properties": { "cmd": { "type": "string" } },
                "required": ["cmd"]
            }
        },
        {
            "name": "os_wm_action",
            "description": "Send a window manager / UI action (`TOGGLE_SHELL`, `TOGGLE_ACTIVITY`, `TOGGLE_WEB`, `FOCUS figments`, or set theme/scale).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "cmd": { "type": "string" },
                    "theme": { "type": "string" },
                    "ui_scale_pct": { "type": "integer" }
                }
            }
        },
        {
            "name": "os_ai_complete",
            "description": "Draw tokens from the native OS ACP TokenBroker (`fast`, `balanced`, `code`, `reasoning`) backed by Codex, Antigravity, and Claude Code MicroVMs or sealed egress_gw keys.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tier": { "type": "string", "enum": ["fast", "balanced", "code", "reasoning"] },
                    "provider": { "type": "string" },
                    "prompt": { "type": "string" },
                    "system": { "type": "string" }
                },
                "required": ["prompt"]
            }
        },
        {
            "name": "os_unit_list",
            "description": "List all dynamically compiled runnable Hirsel units available to run from hirsel-sh.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "os_unit_compile",
            "description": "Dynamically compile Hirsel source code into a cached, Fxfs-persisted runnable CoreIR Unit that can be run directly from hirsel-sh with 0ms compile overhead.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "source": { "type": "string" }
                },
                "required": ["name", "source"]
            }
        },
        {
            "name": "os_unit_run",
            "description": "Execute a previously compiled runnable Hirsel Unit by name with optional arguments.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "args": { "type": "array", "items": { "type": "string" } }
                },
                "required": ["name"]
            }
        },
        {
            "name": "os_instance_list",
            "description": "List all live Hirsel ui@1 instances across Flatland and Figments renderers with state and UI trees.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "os_instance_spawn",
            "description": "Spawn a new live instance of any compiled ui@1 unit (`counter`, `mon`, `browser`, `activity`, ...) on `flatland` or `figments`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "unit": { "type": "string" },
                    "args": { "type": "string" },
                    "target": { "type": "string", "enum": ["flatland", "figments"] }
                },
                "required": ["unit"]
            }
        },
        {
            "name": "os_instance_event",
            "description": "Send a typed UI event to a live ui@1 instance and return its updated state & UI tree.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "event": { "type": "string" },
                    "field": { "type": "string" },
                    "value": { "type": "string" }
                },
                "required": ["id", "event"]
            }
        },
        {
            "name": "os_instance_close",
            "description": "Close a live ui@1 instance by id.",
            "inputSchema": {
                "type": "object",
                "properties": { "id": { "type": "string" } },
                "required": ["id"]
            }
        },
        {
            "name": "os_which",
            "description": "Resolve exact provenance (alias, builtin, system-unit, unit, or live-app) and shadowing for a hirsel-sh command.",
            "inputSchema": {
                "type": "object",
                "properties": { "name": { "type": "string" } },
                "required": ["name"]
            }
        }
    ])
}

pub fn mcp_resources_schema() -> Value {
    json!([
        {
            "uri": "hirsel://tree",
            "name": "Hirsel-OS Live Visual & State Tree",
            "mimeType": "application/json"
        },
        {
            "uri": "hirsel://activity",
            "name": "Zircon Kernel & Process Telemetry",
            "mimeType": "application/json"
        },
        {
            "uri": "hirsel://apps",
            "name": "Live Editable App Internals Registry",
            "mimeType": "application/json"
        },
        {
            "uri": "hirsel://acp/providers",
            "name": "Native ACP Providers (Codex, Antigravity, Claude Code) & Token Tiers",
            "mimeType": "application/json"
        }
    ])
}
