use super::*;
use crate::acp_bridge;
use crate::web_content;
use anyhow::Result;
use fidl_fuchsia_hirsel_acp as facp;
use fidl_fuchsia_hirsel_egress as fegress;
use fuchsia_async as fasync;
use futures::channel::mpsc::UnboundedSender;
use futures::channel::oneshot;
use std::sync::{Arc, Mutex};

#[allow(clippy::too_many_arguments)]
pub(super) async fn dispatch_route(
    method: &str,
    path: &str,
    header_block: &str,
    raw_body: &str,
    body: &str,
    session_token: &str,
    egress: &fegress::GatewayProxy,
    acp_bus: &facp::BusProxy,
    acp_broker: &facp::TokenBrokerProxy,
    tx: &UnboundedSender<ShellMsg>,
    diag: &Arc<Mutex<Vec<String>>>,
) -> Result<(&'static str, &'static str, String)> {
    let (status, content_type, payload): (&str, &str, String) = match (method, path) {
        ("GET", "/_hirsel/acp") | ("GET", "/_hirsel/acp/providers") => {
            match acp_bus.list_providers().await {
                Ok(raw) => ("200 OK", "application/json", raw),
                Err(e) => ("503 Service Unavailable", "application/json", serde_json::json!({ "error": format!("{e}") }).to_string()),
            }
        }
        ("POST", "/_hirsel/acp/rpc") => match acp_bus.rpc(body).await {
            Ok(raw) => ("200 OK", "application/json", raw),
            Err(e) => ("503 Service Unavailable", "application/json", serde_json::json!({ "error": format!("{e}") }).to_string()),
        },
        ("POST", "/_hirsel/acp/complete") => match acp_broker.complete(body).await {
            Ok(raw) => ("200 OK", "application/json", raw),
            Err(e) => ("503 Service Unavailable", "application/json", serde_json::json!({ "error": format!("{e}") }).to_string()),
        },
        ("GET", "/_hirsel/acp/usage") => match acp_broker.usage().await {
            Ok(raw) => ("200 OK", "application/json", raw),
            Err(e) => ("503 Service Unavailable", "application/json", serde_json::json!({ "error": format!("{e}") }).to_string()),
        },
        ("POST", "/_hirsel/acp/config") => match acp_bus.control("set_config", body).await {
            Ok(raw) => ("200 OK", "application/json", raw),
            Err(e) => ("503 Service Unavailable", "application/json", serde_json::json!({ "error": format!("{e}") }).to_string()),
        },
        ("POST", p) if p.starts_with("/_hirsel/acp/providers/") && p.ends_with("/boot") => {
            let name = p
                .trim_start_matches("/_hirsel/acp/providers/")
                .trim_end_matches("/boot");
            match acp_bus.control("vm_boot", name).await {
                Ok(raw) => ("200 OK", "application/json", raw),
                Err(e) => ("503 Service Unavailable", "application/json", serde_json::json!({ "error": format!("{e}") }).to_string()),
            }
        }
        ("POST", p) if p.starts_with("/_hirsel/acp/providers/") && p.ends_with("/stop") => {
            let name = p
                .trim_start_matches("/_hirsel/acp/providers/")
                .trim_end_matches("/stop");
            match acp_bus.control("vm_stop", name).await {
                Ok(raw) => ("200 OK", "application/json", raw),
                Err(e) => ("503 Service Unavailable", "application/json", serde_json::json!({ "error": format!("{e}") }).to_string()),
            }
        }
        ("GET", "/_hirsel/mcp") => (
            "200 OK",
            "application/json",
            serde_json::json!({
                "server": "hirsel-os-mcp",
                "transport": "streamable-http",
                "endpoint": "/_hirsel/mcp",
                "tools": acp_bridge::mcp_tools_schema(),
                "resources": acp_bridge::mcp_resources_schema(),
            })
            .to_string(),
        ),
        ("POST", "/_hirsel/mcp") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::McpRpc {
                request_json: body.to_string(),
                reply: otx,
            });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"mcp"}"#.into()),
            }
        }
        ("GET", "/_hirsel/repl") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::ReplGet { reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"repl"}"#.into()),
            }
        }
        ("POST", "/_hirsel/repl") => {
            let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
            let line = parsed
                .as_ref()
                .and_then(|v| v["line"].as_str().or_else(|| v["code"].as_str()))
                .unwrap_or(body)
                .to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::ReplEval { line, reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("GET", "/_hirsel/units") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::UnitsList { reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"units"}"#.into()),
            }
        }
        ("GET", "/_hirsel/ssh") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::SshStatus { reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"ssh"}"#.into()),
            }
        }
        ("POST", "/_hirsel/ssh/keys") => {
            let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
            let key = parsed
                .as_ref()
                .and_then(|v| v["key"].as_str())
                .unwrap_or(body)
                .trim()
                .to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::SshAddKey { key, reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("POST", "/_hirsel/wm/split") => {
            let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
            let cmd = parsed
                .as_ref()
                .and_then(|v| v["cmd"].as_str())
                .unwrap_or(body)
                .trim();
            if matches!(
                cmd,
                "SPLIT_X_LEFT" | "SPLIT_X_RIGHT" | "SPLIT_Y_UP" | "SPLIT_Y_DOWN" | "SPLIT_RESET"
            ) {
                let (otx, orx) = oneshot::channel();
                let _ = tx.unbounded_send(ShellMsg::WmCommand {
                    cmd: cmd.to_string(),
                    reply: Some(otx),
                });
                match orx.await {
                    Ok(Ok(plan)) => (
                        "200 OK",
                        "application/json",
                        serde_json::json!({
                            "ok": true,
                            "split_x_pct": plan.split_x_pct,
                            "split_y_pct": plan.split_y_pct,
                        })
                        .to_string(),
                    ),
                    _ => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
                }
            } else {
                ("400 Bad Request", "application/json", r#"{"ok":false,"error":"invalid split cmd"}"#.into())
            }
        }
        ("POST", p) if p.starts_with("/_hirsel/units/") && p.ends_with("/compile") => {
            let name = p
                .trim_start_matches("/_hirsel/units/")
                .trim_end_matches("/compile")
                .to_string();
            let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
            let source = parsed
                .as_ref()
                .and_then(|v| v["source"].as_str())
                .unwrap_or(body)
                .to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::UnitCompile { name, source, reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("POST", p) if p.starts_with("/_hirsel/units/") && p.ends_with("/run") => {
            let name = p
                .trim_start_matches("/_hirsel/units/")
                .trim_end_matches("/run")
                .to_string();
            let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
            let args: Vec<String> = parsed
                .as_ref()
                .and_then(|v| v["args"].as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::UnitRun { name, args, reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("POST", p) if p.starts_with("/_hirsel/units/") && p.ends_with("/delete") => {
            let name = p
                .trim_start_matches("/_hirsel/units/")
                .trim_end_matches("/delete")
                .to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::UnitDrop { name, reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("GET", "/_hirsel/instances") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::InstancesList { reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"[]"#.into()),
            }
        }
        ("POST", "/_hirsel/instances/spawn") => {
            let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
            let unit = parsed
                .as_ref()
                .and_then(|v| v["unit"].as_str())
                .unwrap_or("")
                .to_string();
            let args = parsed
                .as_ref()
                .and_then(|v| v["args"].as_str())
                .unwrap_or("")
                .to_string();
            let target = parsed
                .as_ref()
                .and_then(|v| v["target"].as_str())
                .unwrap_or("flatland")
                .to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::InstanceSpawn { unit, args, target, reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("POST", p) if p.starts_with("/_hirsel/instances/") && p.ends_with("/event") => {
            let id = p
                .trim_start_matches("/_hirsel/instances/")
                .trim_end_matches("/event")
                .replace("%23", "#")
                .replace("%20", " ");
            let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
            let event = parsed
                .as_ref()
                .and_then(|v| v["event"].as_str())
                .unwrap_or("")
                .to_string();
            let field = parsed
                .as_ref()
                .and_then(|v| v["field"].as_str())
                .unwrap_or("")
                .to_string();
            let value = parsed
                .as_ref()
                .and_then(|v| v["value"].as_str())
                .unwrap_or("")
                .to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::InstanceEvent { id, event, field, value, reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("POST", p) if p.starts_with("/_hirsel/instances/") && p.ends_with("/move") => {
            let id = p
                .trim_start_matches("/_hirsel/instances/")
                .trim_end_matches("/move")
                .replace("%23", "#")
                .replace("%20", " ");
            let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
            let target = parsed
                .as_ref()
                .and_then(|v| v["target"].as_str())
                .unwrap_or("flatland")
                .to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::InstanceMove { id, target, reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("POST", p) if p.starts_with("/_hirsel/instances/") && p.ends_with("/close") => {
            let id = p
                .trim_start_matches("/_hirsel/instances/")
                .trim_end_matches("/close")
                .replace("%23", "#")
                .replace("%20", " ");
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::InstanceClose { id, reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("GET", p) if p.starts_with("/_hirsel/which/") => {
            let name = p
                .trim_start_matches("/_hirsel/which/")
                .split('?')
                .next()
                .unwrap_or("")
                .to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::Which { name, reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("GET", p) if p == "/_hirsel/devices" || p.starts_with("/_hirsel/devices?") => {
            let mode = p
                .split("mode=")
                .nth(1)
                .map(|s| s.split('&').next().unwrap_or("raw"))
                .unwrap_or("raw")
                .to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::GetDevices { mode, reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("GET", "/_hirsel/tree") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::GetOsTree { reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"tree"}"#.into()),
            }
        }
        ("GET", "/_hirsel/activity") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::GetActivity { reply: otx });
            match orx.await {
                Ok(snap) => ("200 OK", "application/json", serde_json::to_string(&snap)?),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"activity"}"#.into()),
            }
        }
        ("POST", "/_hirsel/activity/restart") => {
            let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
            let name = parsed
                .as_ref()
                .and_then(|v| v["name"].as_str())
                .unwrap_or(body)
                .trim()
                .to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::ActivityRestart { name, reply: Some(otx) });
            match orx.await {
                Ok(Ok(v)) => ("200 OK", "application/json", v.to_string()),
                Ok(Err(e)) => ("400 Bad Request", "application/json", serde_json::json!({"ok": false, "error": format!("{e:#}")}).to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("GET", "/_hirsel/shell") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::ShellGet { reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"shell"}"#.into()),
            }
        }
        ("POST", "/_hirsel/shell") => {
            let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
            let cmd = parsed
                .as_ref()
                .and_then(|v| v["cmd"].as_str())
                .unwrap_or(body)
                .to_string();
            let cols = parsed
                .as_ref()
                .and_then(|v| v["cols"].as_u64())
                .map(|c| c as usize);
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::ShellExec { cmd, cols, reply: Some(otx) });
            match orx.await {
                Ok(res) => ("200 OK", "application/json", serde_json::to_string(&res)?),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("POST", "/_hirsel/hirsel") => {
            let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
            let source = parsed
                .as_ref()
                .and_then(|v| v["source"].as_str())
                .unwrap_or(body)
                .to_string();
            let check_only = parsed
                .as_ref()
                .and_then(|v| v["op"].as_str())
                .map(|o| o == "check")
                .unwrap_or(false);
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::HirselEval { source, check_only, reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("GET", "/_hirsel/apps") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::AppsList { reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"apps":[]}"#.into()),
            }
        }
        ("GET", p) if p.starts_with("/_hirsel/apps/") => {
            let name = p.trim_start_matches("/_hirsel/apps/").trim_end_matches('/').to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::AppGet { name, reply: otx });
            match orx.await {
                Ok(Some(v)) => ("200 OK", "application/json", v.to_string()),
                Ok(None) => ("404 Not Found", "application/json", r#"{"error":"app_not_found"}"#.into()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"apps"}"#.into()),
            }
        }
        ("POST", p) if p.starts_with("/_hirsel/apps/") && p.ends_with("/source") => {
            let name = p
                .trim_start_matches("/_hirsel/apps/")
                .trim_end_matches("/source")
                .to_string();
            let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
            let source = parsed
                .as_ref()
                .and_then(|v| v["source"].as_str())
                .unwrap_or(body)
                .to_string();
            let note = parsed
                .as_ref()
                .and_then(|v| v["note"].as_str())
                .unwrap_or("live update")
                .to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::AppUpdate { name, source, note, reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("POST", p) if p.starts_with("/_hirsel/apps/") && p.ends_with("/rollback") => {
            let name = p
                .trim_start_matches("/_hirsel/apps/")
                .trim_end_matches("/rollback")
                .to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::AppRollback { name, reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("POST", p) if p.starts_with("/_hirsel/apps/") && p.ends_with("/run") => {
            let name = p
                .trim_start_matches("/_hirsel/apps/")
                .trim_end_matches("/run")
                .to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::AppRun { name, reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("POST", "/_hirsel/ui-tree") => {
            let tree = serde_json::from_str::<serde_json::Value>(body).unwrap_or_default();
            let _ = tx.unbounded_send(ShellMsg::SetFigmentsUiTree { tree });
            ("200 OK", "application/json", r#"{"ok":true}"#.to_string())
        }
        ("GET", "/_hirsel/settings") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::GetSettings { reply: otx });
            match orx.await {
                Ok(st) => (
                    "200 OK",
                    "application/json",
                    serde_json::json!({
                        "wifi_enabled": st.wifi_enabled,
                        "wifi_ssid": st.wifi_ssid,
                        "wifi_security": st.wifi_security,
                        "wifi_saved": st.wifi_saved,
                        "wifi_passphrase_len": st.wifi_passphrase_len,
                        "net_mode": st.net_mode,
                        "dns_primary": st.dns_primary,
                        "dns_secondary": st.dns_secondary,
                        "ui_scale_pct": st.ui_scale_pct,
                        "phys_w": st.phys_w,
                        "phys_h": st.phys_h,
                        "settings_open_seq": st.settings_open_seq,
                    })
                    .to_string(),
                ),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"settings"}"#.into()),
            }
        }
        ("POST", "/_hirsel/settings") => {
            let parsed = serde_json::from_str::<serde_json::Value>(body).unwrap_or_default();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::UpdateSettings { payload: parsed, reply: otx });
            match orx.await {
                Ok(st) => (
                    "200 OK",
                    "application/json",
                    serde_json::json!({
                        "ok": true,
                        "wifi_enabled": st.wifi_enabled,
                        "wifi_ssid": st.wifi_ssid,
                        "wifi_security": st.wifi_security,
                        "wifi_saved": st.wifi_saved,
                        "wifi_passphrase_len": st.wifi_passphrase_len,
                        "net_mode": st.net_mode,
                        "dns_primary": st.dns_primary,
                        "dns_secondary": st.dns_secondary,
                        "ui_scale_pct": st.ui_scale_pct,
                        "phys_w": st.phys_w,
                        "phys_h": st.phys_h,
                    })
                    .to_string(),
                ),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"settings"}"#.into()),
            }
        }
        ("GET", "/_hirsel/network") => {
            let eg = egress_health(&egress).await.ok();
            let tls_roots = eg.as_ref().and_then(|v| v["tls_roots"].as_u64()).unwrap_or(99);
            let wlan_present = std::path::Path::new("/svc/fuchsia.wlan.policy.ClientProvider").exists();
            (
                "200 OK",
                "application/json",
                serde_json::json!({
                    "ethernet": "virtio-net · up",
                    "vm_subnet": "10.0.3.2/24 -> FIDL",
                    "tls_roots": tls_roots,
                    "wlan_hardware": wlan_present,
                    "wlan_note": if wlan_present {
                        "WLAN hardware detected · ready to connect."
                    } else {
                        "QEMU virtio-net active · Wi-Fi config persisted on Fxfs for bare-metal WLAN."
                    }
                })
                .to_string(),
            )
        }
        ("GET", "/_hirsel/theme") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::GetTheme { reply: otx });
            match orx.await {
                Ok(theme) => ("200 OK", "application/json", serde_json::json!({ "theme": theme }).to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"theme":"darkroom"}"#.into()),
            }
        }
        ("POST", "/_hirsel/theme") => {
            let parsed = serde_json::from_str::<serde_json::Value>(body).unwrap_or_default();
            let theme = parsed["theme"].as_str().unwrap_or("darkroom").to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::SetTheme { theme, reply: otx });
            match orx.await {
                Ok(t) => ("200 OK", "application/json", serde_json::json!({ "theme": t }).to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"theme"}"#.into()),
            }
        }
        ("GET", "/_hirsel/diag") => {
            let log_lines = diag.lock().map(|g| g.clone()).unwrap_or_default();
            ("200 OK", "application/json", serde_json::json!({ "diag": log_lines }).to_string())
        }
        ("GET", "/") | ("GET", "/index.html") => (
            "200 OK",
            "text/html; charset=utf-8",
            web_content::FIGMENTS_INDEX_HTML.replace("__HIRSEL_TOKEN__", session_token),
        ),
        ("GET", p) if p.starts_with("/app-ui/") => {
            let id = p
                .trim_start_matches("/app-ui/")
                .split('?')
                .next()
                .unwrap_or("")
                .replace("%23", "#")
                .replace("%20", " ");
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::GetTheme { reply: otx });
            let theme = orx.await.unwrap_or_else(|_| "darkroom".to_string());
            (
                "200 OK",
                "text/html; charset=utf-8",
                web_content::render_standalone_instance_html(&id, &theme),
            )
        }
        ("GET", "/_hirsel/ink") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::GetInk { reply: otx });
            match orx.await {
                Ok(strokes) => ("200 OK", "application/json", serde_json::json!({"strokes": strokes}).to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"strokes":[]}"#.into()),
            }
        }
        ("POST", "/_hirsel/ink") => {
            let stroke = serde_json::from_str::<serde_json::Value>(body).unwrap_or_default();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::AddInk { stroke, reply: otx });
            match orx.await {
                Ok(strokes) => ("200 OK", "application/json", serde_json::json!({"strokes": strokes}).to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"ink"}"#.into()),
            }
        }
        ("GET", "/_hirsel/vms") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::ListVms { reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"vms":[]}"#.into()),
            }
        }
        ("POST", "/_hirsel/vms") => {
            let parsed = serde_json::from_str::<serde_json::Value>(body).unwrap_or_default();
            let op = parsed["op"].as_str().unwrap_or("spawn");
            let name = parsed["name"].as_str().unwrap_or("vm-test").to_string();
            if op == "exec" {
                let cmd = parsed["cmd"].as_str().unwrap_or("hostname && uname -r").to_string();
                let (otx, orx) = oneshot::channel();
                let _ = tx.unbounded_send(ShellMsg::ExecNamedVm { name, cmd, reply: otx });
                match orx.await {
                    Ok(Ok(r)) => ("200 OK", "application/json", serde_json::json!({"ok": r.exit_code == 0, "exit_code": r.exit_code, "stdout": r.stdout}).to_string()),
                    Ok(Err(e)) => ("503 Service Unavailable", "application/json", serde_json::json!({"ok": false, "error": format!("{e:#}")}).to_string()),
                    Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
                }
            } else {
                let (otx, orx) = oneshot::channel();
                let _ = tx.unbounded_send(ShellMsg::SpawnNamedVm { name, reply: otx });
                match orx.await {
                    Ok(Ok(v)) => ("200 OK", "application/json", v.to_string()),
                    Ok(Err(e)) => ("500 Internal Server Error", "application/json", serde_json::json!({"ok": false, "error": format!("{e:#}")}).to_string()),
                    Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
                }
            }
        }
        ("GET", "/untrusted") => {
            ("200 OK", "text/html; charset=utf-8", web_content::UNTRUSTED_WEB_HTML.to_string())
        }
        ("GET", "/_hirsel/echo-target") | ("POST", "/_hirsel/echo-target") => {
            // Verifies host-side egress-gw injected the sealed secret header!
            let injected_key = header_block
                .lines()
                .find_map(|l| l.strip_prefix("X-Hirsel-Egress-Key:").or_else(|| l.strip_prefix("x-hirsel-egress-key:")))
                .map(|v| v.trim().to_string())
                .unwrap_or_default();
            (
                "200 OK",
                "application/json",
                serde_json::json!({
                    "echo": "hirsel-egress-target-ok",
                    "method": method,
                    "secret_present": !injected_key.is_empty(),
                    "secret_len": injected_key.len(),
                })
                .to_string(),
            )
        }
        ("GET", "/_hirsel/state") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::GetState { reply: otx });
            match orx.await {
                Ok(st) => ("200 OK", "application/json", serde_json::to_string(&st)?),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"wm"}"#.into()),
            }
        }
        ("GET", "/_hirsel/audit") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::GetAudit { reply: otx });
            match orx.await {
                Ok(log) => ("200 OK", "application/json", serde_json::json!({"audit": log}).to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"audit"}"#.into()),
            }
        }
        ("GET", "/_hirsel/board") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::GetBoard { reply: otx });
            match orx.await {
                Ok(snap) => ("200 OK", "application/json", serde_json::to_string(&snap)?),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"board"}"#.into()),
            }
        }
        ("POST", "/_hirsel/board") => {
            let parsed = serde_json::from_str::<serde_json::Value>(body).unwrap_or_default();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::BoardOp { payload: parsed, reply: otx });
            match orx.await {
                Ok(Ok(snap)) => ("200 OK", "application/json", serde_json::to_string(&snap)?),
                Ok(Err(e)) => ("500 Internal Server Error", "application/json", serde_json::json!({"error": format!("{e:#}")}).to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"board"}"#.into()),
            }
        }
        ("POST", "/_hirsel/agent-run") => {
            let goal = if body.is_empty() { "Audit workstation and publish verified report".to_string() } else { body.to_string() };
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::AgentRun { goal, reply: otx });
            match orx.await {
                Ok(Ok(val)) => ("200 OK", "application/json", val.to_string()),
                Ok(Err(e)) => ("500 Internal Server Error", "application/json", serde_json::json!({"ok": false, "error": format!("{e:#}")}).to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("POST", "/_hirsel/web-navigate") => {
            let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
            let url = parsed
                .as_ref()
                .and_then(|v| v["url"].as_str())
                .unwrap_or(if body.is_empty() { "http://127.0.0.1:7711/untrusted" } else { body })
                .to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::WebNavigate { url, reply: otx });
            match orx.await {
                Ok(Ok(val)) => ("200 OK", "application/json", val.to_string()),
                Ok(Err(e)) => ("500 Internal Server Error", "application/json", serde_json::json!({"ok": false, "error": format!("{e:#}")}).to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("GET", "/_hirsel/egress-health") => {
            match egress_health(&egress).await {
                Ok(val) => ("200 OK", "application/json", val.to_string()),
                Err(e) => ("503 Service Unavailable", "application/json", serde_json::json!({"ok": false, "error": format!("{e:#}")}).to_string()),
            }
        }
        ("GET", "/_hirsel/system") => {
            let eg = egress_health(&egress).await.ok();
            let vulkan_present = std::path::Path::new("/svc/fuchsia.vulkan.loader.Loader").exists();
            let audio_present = std::path::Path::new("/svc/fuchsia.media.Audio").exists();
            let fxfs_present = std::path::Path::new("/data").exists();
            (
                "200 OK",
                "application/json",
                serde_json::json!({
                    "os": "Hirsel-OS Desktop",
                    "kernel": "Zircon + AMD SVM/NPT",
                    "compositor": "Fuchsia Scenic Flatland + sysmem2",
                    "browser": "Native Chromium 160 (HTML-in-Canvas)",
                    "places": ["hirsel-wm", "hirsel-board", "hirsel-agent", "hirsel-js"],
                    "isolation": {
                        "egress_gw": "private FIDL hirsel.egress.Gateway (zero TCP ports)",
                        "vm_host": "zero /svc pipe relay -> FIDL egress_gw.cm",
                        "figments_api": "per-boot 128-bit X-Hirsel-Token nonce",
                        "untrusted_web": "isolated port :7712 with zero /_hirsel/* routes"
                    },
                    "microvm": { "name": "vm-dev", "guest": "Linux 6.1.102 SMP (2 vCPUs)", "net": "zero-/svc virtio-net -> pipe -> FIDL egress_gw.cm" },
                    "hardware": { "vulkan_loader": vulkan_present, "audio_core": audio_present, "fxfs_data": fxfs_present },
                    "egress_gw": eg
                })
                .to_string(),
            )
        }
        ("GET", "/_hirsel/secrets") => {
            match egress_list_secrets(&egress).await {
                Ok(val) => ("200 OK", "application/json", val.to_string()),
                Err(e) => ("503 Service Unavailable", "application/json", serde_json::json!({"error": format!("{e:#}")}).to_string()),
            }
        }
        ("POST", "/_hirsel/secrets") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::GetState { reply: otx });
            let sas_ok = matches!(orx.await, Ok(st) if st.sas && !st.capture_allowed);
            let parsed = serde_json::from_str::<serde_json::Value>(body).unwrap_or_default();
            let host = parsed["host"].as_str().unwrap_or("");
            let value = parsed["value"].as_str().unwrap_or("");
            match egress_store_secret(&egress, host, value, sas_ok).await {
                Ok((200, val)) => ("200 OK", "application/json", val.to_string()),
                Ok((403, val)) => ("403 Forbidden", "application/json", val.to_string()),
                Ok((_, val)) => ("400 Bad Request", "application/json", val.to_string()),
                Err(e) => ("503 Service Unavailable", "application/json", serde_json::json!({"error": format!("{e:#}")}).to_string()),
            }
        }
        ("POST", "/_hirsel/client-diag") => {
            let info = serde_json::from_str::<serde_json::Value>(body).unwrap_or_else(|_| serde_json::json!({"raw": body}));
            let _ = tx.unbounded_send(ShellMsg::SetClientDiag { info });
            ("200 OK", "application/json", r#"{"ok":true}"#.to_string())
        }
        ("GET", "/_hirsel/client-diag") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::GetClientDiag { reply: otx });
            match orx.await {
                Ok(v) => ("200 OK", "application/json", v.to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"client_diag"}"#.into()),
            }
        }
        ("POST", "/_hirsel/click") => {
            let parsed = serde_json::from_str::<serde_json::Value>(body).unwrap_or_default();
            let x = parsed["x"].as_f64().unwrap_or(0.0) as f32;
            let y = parsed["y"].as_f64().unwrap_or(0.0) as f32;
            let _ = tx.unbounded_send(ShellMsg::MouseClick { x, y });
            // Wait briefly for state sync
            fasync::Timer::new(std::time::Duration::from_millis(80)).await;
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::GetState { reply: otx });
            match orx.await {
                Ok(st) => ("200 OK", "application/json", serde_json::to_string(&st)?),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"click"}"#.into()),
            }
        }
        ("POST", "/_hirsel/type") => {
            for ch in raw_body.chars() {
                if ch == '\t' {
                    let _ = tx.unbounded_send(ShellMsg::SasCycleHost);
                } else if ch == '\n' || ch == '\r' {
                    let _ = tx.unbounded_send(ShellMsg::DevKeyEnter);
                } else if !ch.is_control() {
                    let _ = tx.unbounded_send(ShellMsg::DevKeyChar(ch));
                }
            }
            ("200 OK", "application/json", r#"{"ok":true}"#.to_string())
        }
        ("GET", "/_hirsel/vm-status") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::VmStatus { reply: otx });
            match orx.await {
                Ok(ready) => ("200 OK", "application/json", serde_json::json!({"vm_ready": ready}).to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"vm"}"#.into()),
            }
        }
        ("POST", "/_hirsel/codemode") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::JsEval { code: body.to_string(), reply: otx });
            match orx.await {
                Ok(Ok(val)) => ("200 OK", "application/json", val.to_string()),
                Ok(Err(e)) => ("500 Internal Server Error", "application/json", serde_json::json!({"ok": false, "error": format!("{e:#}")}).to_string()),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false,"error":"channel"}"#.into()),
            }
        }
        ("POST", "/_hirsel/stage") => {
            let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
            let host = parsed.as_ref().and_then(|v| v["host"].as_str()).unwrap_or("127.0.0.1").to_string();
            let scheme = parsed.as_ref().and_then(|v| v["scheme"].as_str()).unwrap_or("http").to_string();
            let port = parsed.as_ref().and_then(|v| v["port"].as_u64()).unwrap_or(if scheme == "https" { 443 } else { 7780 }) as u16;
            let eff_path = parsed.as_ref().and_then(|v| v["path"].as_str()).unwrap_or("/_hirsel/echo-target").to_string();
            let eff_method = parsed.as_ref().and_then(|v| v["method"].as_str()).unwrap_or("POST").to_string();
            let cost = parsed.as_ref().and_then(|v| v["cost_micros"].as_u64()).unwrap_or(250_000);
            let summary = parsed.as_ref().and_then(|v| v["summary"].as_str()).unwrap_or("POST_/repos/Ascending-AI/figments/pulls").to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::StageEffect {
                effect: StagedHttpEffect { host, port, scheme, path: eff_path, method: eff_method },
                cost_micros: cost,
                summary,
                reply: Some(otx),
            });
            match orx.await {
                Ok(Ok(st)) => ("200 OK", "application/json", serde_json::to_string(&st)?),
                _ => ("500 Internal Server Error", "application/json", r#"{"error":"stage"}"#.into()),
            }
        }
        ("POST", "/_hirsel/approve") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::ApprovePending { reply: Some(otx) });
            match orx.await {
                Ok(Ok(val)) => ("200 OK", "application/json", val.to_string()),
                _ => ("500 Internal Server Error", "application/json", r#"{"error":"approve"}"#.into()),
            }
        }
        ("POST", "/_hirsel/spoof-focus") => {
            let target = if body.is_empty() { "web_untrusted" } else { body };
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::WmCommand {
                cmd: format!("CLIENT_FOCUS {target}"),
                reply: Some(otx),
            });
            match orx.await {
                Ok(Ok(st)) => ("200 OK", "application/json", serde_json::to_string(&st)?),
                _ => ("500 Internal Server Error", "application/json", r#"{"error":"spoof"}"#.into()),
            }
        }
        ("POST", "/_hirsel/cmd") => {
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::WmCommand {
                cmd: body.to_string(),
                reply: Some(otx),
            });
            match orx.await {
                Ok(Ok(st)) => ("200 OK", "application/json", serde_json::to_string(&st)?),
                _ => ("500 Internal Server Error", "application/json", r#"{"error":"cmd"}"#.into()),
            }
        }
        ("POST", "/_hirsel/clipboard") => {
            let parsed = serde_json::from_str::<serde_json::Value>(body).unwrap_or_default();
            let domain = parsed["domain"].as_str().unwrap_or("figments").to_string();
            let text = parsed["text"].as_str().unwrap_or("").to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::ClipSet { domain, text, reply: otx });
            match orx.await {
                Ok(Ok(st)) => ("200 OK", "application/json", serde_json::to_string(&st)?),
                _ => ("500 Internal Server Error", "application/json", r#"{"error":"clip"}"#.into()),
            }
        }
        ("POST", "/_hirsel/powerbox-paste") => {
            let parsed = serde_json::from_str::<serde_json::Value>(body).unwrap_or_default();
            let from = parsed["from"].as_str().unwrap_or("figments").to_string();
            let to = parsed["to"].as_str().unwrap_or("vm_dev").to_string();
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::PowerboxPaste { from, to, reply: otx });
            match orx.await {
                Ok(Ok(val)) => ("200 OK", "application/json", val.to_string()),
                _ => ("500 Internal Server Error", "application/json", r#"{"error":"powerbox"}"#.into()),
            }
        }
        ("POST", "/_hirsel/dev-exec") => {
            let cmd = if body.is_empty() { "uname -a".to_string() } else { body.to_string() };
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::DevExec { cmd, reply: Some(otx) });
            match orx.await {
                Ok(Ok(res)) => (
                    "200 OK",
                    "application/json",
                    serde_json::json!({
                        "ok": res.exit_code == 0,
                        "exit_code": res.exit_code,
                        "stdout": res.stdout,
                        "vm": "linux-6.1.102-amd-svm"
                    })
                    .to_string(),
                ),
                Ok(Err(e)) => (
                    "503 Service Unavailable",
                    "application/json",
                    serde_json::json!({"ok": false, "error": format!("{e:#}")}).to_string(),
                ),
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"ok":false}"#.into()),
            }
        }
        ("POST", "/_hirsel/proxy") => {
            // Enforces Caretaker revocation via hirsel-wm, then forwards to isolated egress_gw.cm (TLS 1.3 + sealed vault!)
            let (otx, orx) = oneshot::channel();
            let _ = tx.unbounded_send(ShellMsg::GetState { reply: otx });
            match orx.await {
                Ok(st) if !st.agent_conn => (
                    "403 Forbidden",
                    "application/json",
                    serde_json::json!({
                        "allowed": false,
                        "reason": "caretaker_connection_revoked"
                    })
                    .to_string(),
                ),
                Ok(_) => match egress_proxy(&egress, body).await {
                    Ok((200, val)) => ("200 OK", "application/json", val.to_string()),
                    Ok((403, val)) => ("403 Forbidden", "application/json", val.to_string()),
                    Ok((_, val)) => ("502 Bad Gateway", "application/json", val.to_string()),
                    Err(e) => (
                        "503 Service Unavailable",
                        "application/json",
                        serde_json::json!({"allowed": false, "error": format!("{e:#}")}).to_string(),
                    ),
                },
                Err(_) => ("500 Internal Server Error", "application/json", r#"{"error":"wm"}"#.into()),
            }
        }
        _ => ("404 Not Found", "text/plain", "Not Found".to_string()),
    };

    Ok((status, content_type, payload))
}
