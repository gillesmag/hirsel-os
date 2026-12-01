use super::*;
use crate::acp_bridge;
use crate::assets_client;
use crate::web_content;
use anyhow::Result;
use fidl_fuchsia_hirsel_acp as facp;
use fidl_fuchsia_hirsel_egress as fegress;
use fuchsia_async as fasync;
use futures::channel::mpsc::UnboundedSender;
use futures::channel::oneshot;
use futures::{AsyncReadExt, AsyncWriteExt, StreamExt};
use log::{error, info, warn};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};

pub(super) fn spawn_http_server(
    port: u16,
    role: HttpRole,
    session_token: String,
    egress: fegress::GatewayProxy,
    acp_bus: facp::BusProxy,
    acp_broker: facp::TokenBrokerProxy,
    tx: UnboundedSender<ShellMsg>,
    diag: Arc<Mutex<Vec<String>>>,
    web_apps: Arc<Mutex<HashMap<String, String>>>,
) {
    fasync::Task::local(async move {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port);
        let listener = match fasync::net::TcpListener::bind(&addr) {
            Ok(l) => {
                info!("Hirsel-OS HTTP listener on 0.0.0.0:{port}");
                l
            }
            Err(e) => {
                error!("Failed to bind HTTP server on port {port}: {e:?}");
                return;
            }
        };
        let mut incoming = listener.accept_stream();
        while let Some(conn) = incoming.next().await {
            if let Ok((stream, _peer)) = conn {
                let tx_conn = tx.clone();
                let diag_conn = diag.clone();
                let tok = session_token.clone();
                let eg = egress.clone();
                let ab = acp_bus.clone();
                let tk = acp_broker.clone();
                let wa = web_apps.clone();
                fasync::Task::local(async move {
                    let _ = handle_http_conn(stream, role, &tok, eg, ab, tk, tx_conn, diag_conn, wa).await;
                })
                .detach();
            }
        }
    })
    .detach();
}

async fn handle_acp_ws(
    stream: fasync::net::TcpStream,
    ws_key: &str,
    acp_bus: facp::BusProxy,
) -> Result<()> {
    let accept = acp_bridge::ws_accept_key(ws_key);
    let handshake = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    let (mut tcp_r, tcp_w) = stream.split();
    let tcp_w = Arc::new(futures::lock::Mutex::new(tcp_w));
    {
        let mut w = tcp_w.lock().await;
        w.write_all(handshake.as_bytes()).await?;
        w.flush().await?;
    }

    // Subscribe to live ACP session/update notifications from hirsel_acp.cm
    let (ev_local, ev_remote) = zx::Socket::create_stream();
    let _ = acp_bus.open_stream("", ev_remote).await;
    let tcp_w_ev = Arc::clone(&tcp_w);
    fasync::Task::local(async move {
        let mut ev_reader = futures::io::BufReader::new(fasync::Socket::from_socket(ev_local));
        let mut line = String::new();
        loop {
            line.clear();
            match futures::AsyncBufReadExt::read_line(&mut ev_reader, &mut line).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let frame = acp_bridge::ws_encode_text_frame(line.trim());
                    let mut w = tcp_w_ev.lock().await;
                    if w.write_all(&frame).await.is_err() {
                        break;
                    }
                    let _ = w.flush().await;
                }
            }
        }
    })
    .detach();

    let mut rx_buf = Vec::<u8>::new();
    let mut chunk = [0u8; 4096];
    loop {
        match tcp_r.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                rx_buf.extend_from_slice(&chunk[..n]);
                while let Some(frame) = acp_bridge::ws_try_decode_frame(&mut rx_buf) {
                    match frame {
                        acp_bridge::WsFrame::Text(txt) => {
                            let resp = acp_bus.rpc(&txt).await.unwrap_or_else(|e| {
                                serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": null,
                                    "error": { "code": -32000, "message": format!("{e}") }
                                })
                                .to_string()
                            });
                            let out = acp_bridge::ws_encode_text_frame(&resp);
                            let mut w = tcp_w.lock().await;
                            if w.write_all(&out).await.is_err() {
                                return Ok(());
                            }
                            let _ = w.flush().await;
                        }
                        acp_bridge::WsFrame::Ping(p) => {
                            let pong = acp_bridge::ws_encode_pong(&p);
                            let mut w = tcp_w.lock().await;
                            let _ = w.write_all(&pong).await;
                            let _ = w.flush().await;
                        }
                        acp_bridge::WsFrame::Close => return Ok(()),
                        acp_bridge::WsFrame::Ignore => {}
                    }
                }
            }
        }
    }
    Ok(())
}

async fn handle_http_conn(
    mut stream: fasync::net::TcpStream,
    role: HttpRole,
    session_token: &str,
    egress: fegress::GatewayProxy,
    acp_bus: facp::BusProxy,
    acp_broker: facp::TokenBrokerProxy,
    tx: UnboundedSender<ShellMsg>,
    diag: Arc<Mutex<Vec<String>>>,
    web_apps: Arc<Mutex<HashMap<String, String>>>,
) -> Result<()> {
    let mut raw_req = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let mut header_end: Option<usize> = None;
    let mut content_len: usize = 0;
    loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        raw_req.extend_from_slice(&tmp[..n]);
        if header_end.is_none()
            && let Some(pos) = raw_req.windows(4).position(|w| w == b"\r\n\r\n")
        {
            header_end = Some(pos + 4);
            let hdr_str = String::from_utf8_lossy(&raw_req[..pos]);
            for line in hdr_str.lines() {
                if let Some((k, v)) = line.split_once(':')
                    && k.trim().eq_ignore_ascii_case("content-length")
                {
                    content_len = v.trim().parse::<usize>().unwrap_or(0).min(256 * 1024);
                }
            }
        }
        if let Some(hend) = header_end {
            if raw_req.len() >= hend + content_len {
                break;
            }
        }
        if raw_req.len() >= 262144 {
            break;
        }
    }
    if raw_req.is_empty() {
        return Ok(());
    }
    let req = String::from_utf8_lossy(&raw_req);
    let mut lines = req.lines();
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let path = parts.next().unwrap_or("/");
    let header_block = req.split("\r\n\r\n").next().unwrap_or("");
    let raw_body = req.split("\r\n\r\n").nth(1).unwrap_or("");
    let body = raw_body.trim();

    // Delegate ALL static `/assets/*` requests (fonts, themes.css, figments-canvas.js, hirsel-ui.js)
    // to the isolated pure-Hirsel `hirsel-assets` (`std.http` + `std.assets`) Place on 127.0.0.1:7713!
    if (method == "GET" || method == "HEAD") && path.starts_with("/assets/") {
        if let Err(e) = assets_client::proxy_asset_request(method, path, header_block, &mut stream).await {
            warn!("hirsel-assets proxy error for {path}: {e:#}");
            let msg = "asset place unavailable";
            let resp = format!(
                "HTTP/1.1 503 Service Unavailable\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{msg}",
                msg.len()
            );
            stream.write_all(resp.as_bytes()).await?;
            stream.flush().await?;
        }
        return Ok(());
    }

    // Isolated Untrusted Web Server (:7712): ZERO privileged /_hirsel/* routes!
    if role == HttpRole::UntrustedWeb {
        let (status, content_type, payload) = match (method, path) {
            ("GET", "/") | ("GET", "/untrusted") => (
                "200 OK",
                "text/html; charset=utf-8",
                web_content::UNTRUSTED_WEB_HTML.to_string(),
            ),
            ("GET", p) if p.starts_with("/app/") => {
                let slug = p.trim_start_matches("/app/").split('?').next().unwrap_or("live");
                let doc = web_apps.lock().ok().and_then(|m| m.get(slug).cloned());
                match doc {
                    Some(html) => ("200 OK", "text/html; charset=utf-8", html),
                    None => ("404 Not Found", "text/plain", format!("no live web app `{slug}`")),
                }
            }
            ("POST", "/_untrusted/spoof-focus") => {
                let (otx, orx) = oneshot::channel();
                let _ = tx.unbounded_send(ShellMsg::WmCommand {
                    cmd: "CLIENT_FOCUS web_untrusted".to_string(),
                    reply: Some(otx),
                });
                match orx.await {
                    Ok(Ok(st)) => (
                        "200 OK",
                        "application/json",
                        serde_json::json!({
                            "focused": st.focused,
                            "capture_allowed": st.capture_allowed
                        })
                        .to_string(),
                    ),
                    _ => ("500 Internal Server Error", "application/json", r#"{"error":"spoof"}"#.into()),
                }
            }
            _ => ("404 Not Found", "application/json", r#"{"error":"isolated_untrusted_origin"}"#.to_string()),
        };
        let resp = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        );
        stream.write_all(resp.as_bytes()).await?;
        stream.flush().await?;
        return Ok(());
    }

    // Host Control API (:7780): reject browser cross-origin requests (`Origin` or `Sec-Fetch-Site`)
    // so untrusted web pages in Chromium can NEVER drive host-side control routes!
    if role == HttpRole::HostControl {
        let has_browser_origin = header_block.lines().any(|l| {
            if let Some((k, _)) = l.split_once(':') {
                let kl = k.trim();
                kl.eq_ignore_ascii_case("origin") || kl.eq_ignore_ascii_case("sec-fetch-site")
            } else {
                false
            }
        });
        if has_browser_origin {
            let err_body = r#"{"error":"browser_origin_blocked_on_host_control"}"#;
            let resp = format!(
                "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{err_body}",
                err_body.len()
            );
            stream.write_all(resp.as_bytes()).await?;
            stream.flush().await?;
            return Ok(());
        }
    }

    // Figments Web Server (:7711): require per-boot 128-bit capability nonce on all POST /_hirsel/* mutations!
    if role == HttpRole::Figments && method == "POST" && path.starts_with("/_hirsel/") {
        let supplied = header_block
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                if k.trim().eq_ignore_ascii_case("x-hirsel-token") {
                    Some(v.trim())
                } else {
                    None
                }
            })
            .unwrap_or("");
        if supplied != session_token {
            let err_body = r#"{"error":"missing_or_invalid_hirsel_token"}"#;
            let resp = format!(
                "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{err_body}",
                err_body.len()
            );
            stream.write_all(resp.as_bytes()).await?;
            stream.flush().await?;
            return Ok(());
        }
    }

    // Native ACP WebSocket upgrade on Control API (:7780) & Figments (:7711)
    if method == "GET" && path == "/_hirsel/acp" {
        if let Some(ws_key) = header_block.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            if k.trim().eq_ignore_ascii_case("sec-websocket-key") {
                Some(v.trim().to_string())
            } else {
                None
            }
        }) {
            return handle_acp_ws(stream, &ws_key, acp_bus).await;
        }
    }


    let (status, content_type, payload) = super::http_routes::dispatch_route(
        method,
        path,
        header_block,
        raw_body,
        body,
        session_token,
        &egress,
        &acp_bus,
        &acp_broker,
        &tx,
        &diag,
    )
    .await?;

    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    stream.write_all(resp.as_bytes()).await?;
    stream.flush().await?;
    Ok(())
}


