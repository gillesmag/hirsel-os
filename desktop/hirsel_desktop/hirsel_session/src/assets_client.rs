// Spawns pure-Hirsel `/pkg/bin/hirsel-assets` (`std.http` + `std.assets` static asset server)
// inside an isolated child Zircon Job with ONLY read-only `/pkg` and `/svc` (socket provider).
// Serves all `/assets/*` (figments-canvas.js, hirsel-ui.js, themes.css, fonts/*) over loopback
// 127.0.0.1:7713 with strong SHA-256 ETags, 304 Not Modified, Accept-Encoding, and byte ranges.

use anyhow::{Context, Result, anyhow};
use fidl::endpoints::Proxy;
use fidl_fuchsia_io as fio;
use fuchsia_async as fasync;
use fuchsia_runtime::{HandleInfo, HandleType, job_default};
use futures::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, io::BufReader};
use log::info;
use serde_json::Value;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

pub const ASSETS_PORT: u16 = 7713;

pub struct AssetsClient {
    _job: zx::Job,
    process: zx::Process,
    _stdout: BufReader<fasync::Socket>,
    _stderr: zx::Socket,
    pub banner: Value,
}

impl AssetsClient {
    pub async fn spawn() -> Result<Self> {
        let job = job_default()
            .create_child_job()
            .context("create child Zircon Job for hirsel-assets")?;

        let (stdout_host, stdout_child) = zx::Socket::create_stream();
        let (stderr_host, stderr_child) = zx::Socket::create_stream();

        let pkg_dir = fuchsia_fs::directory::open_in_namespace(
            "/pkg",
            fio::PERM_READABLE | fio::PERM_EXECUTABLE,
        )
        .context("open read-only /pkg for hirsel-assets")?
        .into_client_end()
        .map_err(|_| anyhow!("into_client_end(/pkg) failed"))?;

        let svc_dir = fuchsia_fs::directory::open_in_namespace("/svc", fio::PERM_READABLE)
            .context("open /svc for hirsel-assets socket provider")?
            .into_client_end()
            .map_err(|_| anyhow!("into_client_end(/svc) failed"))?;

        let mut actions = vec![
            fdio::SpawnAction::set_name(c"hirsel-assets"),
            fdio::SpawnAction::add_handle(
                HandleInfo::new(HandleType::FileDescriptor, 1),
                stdout_child.into_handle(),
            ),
            fdio::SpawnAction::add_handle(
                HandleInfo::new(HandleType::FileDescriptor, 2),
                stderr_child.into_handle(),
            ),
            fdio::SpawnAction::add_namespace_entry(c"/pkg", pkg_dir.into_channel().into_handle()),
            fdio::SpawnAction::add_namespace_entry(c"/svc", svc_dir.into_channel().into_handle()),
        ];
        if let Ok(utc) = fuchsia_runtime::duplicate_utc_clock_handle(zx::Rights::SAME_RIGHTS) {
            actions.push(fdio::SpawnAction::add_handle(
                HandleInfo::new(HandleType::ClockUtc, 0),
                utc.into_handle(),
            ));
        }

        let process = fdio::spawn_etc(
            &job,
            fdio::SpawnOptions::DEFAULT_LOADER,
            c"/pkg/bin/hirsel-assets",
            &[c"hirsel-assets"],
            None,
            &mut actions,
        )
        .map_err(|(s, m)| anyhow!("spawn /pkg/bin/hirsel-assets failed: {s}: {m}"))?;

        let pid = process.koid().map(|k| k.raw_koid()).unwrap_or(0);
        let mut stdout = BufReader::new(fasync::Socket::from_socket(stdout_host));

        let mut line = String::new();
        let n = stdout
            .read_line(&mut line)
            .await
            .context("read hirsel-assets ready banner")?;
        if n == 0 {
            let mut ebuf = [0u8; 512];
            let err_txt = match stderr_host.read(&mut ebuf) {
                Ok(en) => String::from_utf8_lossy(&ebuf[..en]).to_string(),
                Err(_) => String::new(),
            };
            return Err(anyhow!(
                "hirsel-assets exited before ready banner (stderr={err_txt:?})"
            ));
        }
        let banner: Value = serde_json::from_str(line.trim())
            .with_context(|| format!("parse hirsel-assets banner: {}", line.trim()))?;
        if banner["ready"].as_bool() != Some(true) {
            return Err(anyhow!("hirsel-assets startup failed: {banner}"));
        }
        info!("Spawned pure-Hirsel std.assets HTTP Place (pid koid={pid}): {banner}");

        Ok(Self {
            _job: job,
            process,
            _stdout: stdout,
            _stderr: stderr_host,
            banner,
        })
    }

    pub fn process(&self) -> &zx::Process {
        &self.process
    }
}

/// Forward a `GET` or `HEAD` `/assets/*` request to the pure-Hirsel `hirsel-assets`
/// Place on `127.0.0.1:7713`, preserving conditional & range headers (`If-None-Match`,
/// `Accept-Encoding`, `Range`, `If-Range`) and streaming the exact HTTP/1.1 response back.
pub async fn proxy_asset_request(
    method: &str,
    path: &str,
    header_block: &str,
    client: &mut fasync::net::TcpStream,
) -> Result<()> {
    let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), ASSETS_PORT);
    let mut upstream = fasync::net::TcpStream::connect(addr)
        .context("connect to pure-Hirsel hirsel-assets on 127.0.0.1:7713")?
        .await
        .context("await connect to pure-Hirsel hirsel-assets")?;

    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{ASSETS_PORT}\r\nConnection: close\r\n"
    );
    for line in header_block.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            let kl = k.trim();
            if kl.eq_ignore_ascii_case("if-none-match")
                || kl.eq_ignore_ascii_case("accept-encoding")
                || kl.eq_ignore_ascii_case("range")
                || kl.eq_ignore_ascii_case("if-range")
            {
                req.push_str(kl);
                req.push_str(": ");
                req.push_str(v.trim());
                req.push_str("\r\n");
            }
        }
    }
    req.push_str("\r\n");

    upstream.write_all(req.as_bytes()).await?;
    upstream.flush().await?;

    let mut buf = [0u8; 8192];
    loop {
        let n = upstream.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        client.write_all(&buf[..n]).await?;
    }
    client.flush().await?;
    Ok(())
}
