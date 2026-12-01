// Unified client for `/pkg/bin/hirsel-places`: spawns ONE zero-ambient pure-Hirsel Zircon Job
// hosting the three formally-verified (`std.model.explore`) deterministic state machines:
//   - `hirsel-wm`    (Window Manager, SAS lockdown, focus & outbox policy)
//   - `hirsel-board` (Spatial Board cards, edges & camera, persisted to `/data/board.json`)
//   - `hirsel-agent` (Autonomous Agent planner)

use anyhow::{Context, Result, anyhow};
use fuchsia_async as fasync;
use fuchsia_runtime::{HandleInfo, HandleType, job_default};
use futures::{AsyncBufReadExt, AsyncWriteExt, io::BufReader};
use log::info;
use serde::{Deserialize, Serialize};
use std::io::Write as _;

const BOARD_SNAPSHOT_PATH: &str = "/data/board.json";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RectJson {
    pub x: u64,
    pub y: u64,
    pub w: u64,
    pub h: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct OutboxJson {
    pub id: u64,
    pub digest: u64,
    pub cost_micros: u64,
    pub status: String,
    pub target: String,
    pub summary: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct LayoutJson {
    pub figments: RectJson,
    pub vm_dev: Option<RectJson>,
    #[serde(default)]
    pub activity: Option<RectJson>,
    pub web: Option<RectJson>,
    pub ceremony: Option<RectJson>,
}

fn default_split_x() -> u64 {
    58
}

fn default_split_y() -> u64 {
    50
}

fn default_active_ws() -> u64 {
    1
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceSummaryJson {
    pub id: u64,
    pub name: String,
    pub window_count: u64,
    #[serde(default)]
    pub col_count: u64,
    pub active: bool,
    #[serde(default)]
    pub has_fullscreen: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlacedWinJson {
    pub id: String,
    pub domain: String,
    pub ws: u64,
    pub placement: String,
    pub layer: String,
    pub visible: bool,
    pub focused: bool,
    pub tabbed: bool,
    pub col: u64,
    pub tab_idx: u64,
    pub tab_count: u64,
    pub x: u64,
    pub y: u64,
    pub w: u64,
    pub h: u64,
    pub z: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TabEntryJson {
    pub id: String,
    pub active: bool,
    pub focused: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TabBarJson {
    pub col: u64,
    pub x: u64,
    pub y: u64,
    pub w: u64,
    pub h: u64,
    pub active_idx: u64,
    pub tabs: Vec<TabEntryJson>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScenePlan {
    pub w: u64,
    pub h: u64,
    #[serde(default = "default_split_x")]
    pub split_x_pct: u64,
    #[serde(default = "default_split_y")]
    pub split_y_pct: u64,
    pub room: String,
    pub focused: String,
    #[serde(default)]
    pub focused_domain: String,
    #[serde(default = "default_active_ws")]
    pub active_ws: u64,
    #[serde(default)]
    pub fullscreen: Option<String>,
    #[serde(default)]
    pub scratchpad_count: u64,
    #[serde(default)]
    pub scratchpad_visible: Option<String>,
    #[serde(default)]
    pub display_too_small: bool,
    pub sas: bool,
    pub capture_allowed: bool,
    pub agent_conn: bool,
    pub bank_spent_micros: u64,
    pub bank_limit_micros: u64,
    pub approved: u64,
    pub denied: u64,
    pub powerbox_transfers: u64,
    #[serde(default)]
    pub error: Option<String>,
    pub outbox: OutboxJson,
    pub layout: LayoutJson,
    #[serde(default)]
    pub workspaces: Vec<WorkspaceSummaryJson>,
    #[serde(default)]
    pub windows: Vec<PlacedWinJson>,
    #[serde(default)]
    pub tab_bars: Vec<TabBarJson>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BoardCard {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub body: String,
    pub tone: String,
    pub x: u64,
    pub y: u64,
    pub w: u64,
    pub h: u64,
    pub rev: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BoardEdge {
    pub from: String,
    pub to: String,
    pub label: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BoardCamera {
    pub cx: u64,
    pub cy: u64,
    pub zoom_pct: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BoardSnapshot {
    pub rev: u64,
    pub camera: BoardCamera,
    pub cards: Vec<BoardCard>,
    pub edges: Vec<BoardEdge>,
}

#[derive(Deserialize)]
struct PlacesBanner {
    ready: bool,
    engine: String,
    wm: ScenePlan,
    board: BoardSnapshot,
    agent: serde_json::Value,
}

fn clean_field(s: &str) -> String {
    s.replace(['\t', '\r', '\n'], " ")
}

pub struct PlacesClient {
    _job: zx::Job,
    process: zx::Process,
    stdin: fasync::Socket,
    stdout: BufReader<fasync::Socket>,
    stderr: zx::Socket,
    pub wm_latest: ScenePlan,
    pub board_latest: BoardSnapshot,
    pub agent_latest: serde_json::Value,
}

impl PlacesClient {
    pub async fn spawn() -> Result<Self> {
        let job = job_default()
            .create_child_job()
            .context("create child Zircon Job for hirsel-places")?;

        let (stdin_host, stdin_child) = zx::Socket::create_stream();
        let (stdout_host, stdout_child) = zx::Socket::create_stream();
        let (stderr_host, stderr_child) = zx::Socket::create_stream();

        let mut actions = vec![
            fdio::SpawnAction::set_name(c"hirsel-places"),
            fdio::SpawnAction::add_handle(
                HandleInfo::new(HandleType::FileDescriptor, 0),
                stdin_child.into_handle(),
            ),
            fdio::SpawnAction::add_handle(
                HandleInfo::new(HandleType::FileDescriptor, 1),
                stdout_child.into_handle(),
            ),
            fdio::SpawnAction::add_handle(
                HandleInfo::new(HandleType::FileDescriptor, 2),
                stderr_child.into_handle(),
            ),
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
            c"/pkg/bin/hirsel-places",
            &[c"hirsel-places"],
            None,
            &mut actions,
        )
        .map_err(|(s, m)| anyhow!("spawn /pkg/bin/hirsel-places failed: {s}: {m}"))?;

        let pid = process.koid().map(|k| k.raw_koid()).unwrap_or(0);
        let stdin = fasync::Socket::from_socket(stdin_host);
        let mut stdout = BufReader::new(fasync::Socket::from_socket(stdout_host));

        let mut line = String::new();
        let n = stdout
            .read_line(&mut line)
            .await
            .context("read initial hirsel-places banner")?;
        if n == 0 {
            return Err(anyhow!("hirsel-places closed stdout before banner"));
        }
        let banner: PlacesBanner = serde_json::from_str(line.trim())
            .with_context(|| format!("parse hirsel-places banner: {}", line.trim()))?;
        if !banner.ready {
            return Err(anyhow!("hirsel-places reported ready=false"));
        }
        info!(
            "Spawned unified pure-Hirsel {} (pid koid={pid}, zero ambient handles): wm={}x{} room={} focused={} board_cards={}",
            banner.engine,
            banner.wm.w,
            banner.wm.h,
            banner.wm.room,
            banner.wm.focused,
            banner.board.cards.len(),
        );

        let mut client = Self {
            _job: job,
            process,
            stdin,
            stdout,
            stderr: stderr_host,
            wm_latest: banner.wm,
            board_latest: banner.board,
            agent_latest: banner.agent,
        };
        client.hydrate_board_from_disk().await;
        Ok(client)
    }

    pub fn process(&self) -> &zx::Process {
        &self.process
    }

    fn diag_child(&self) -> String {
        let rc = self.process.info().map(|i| i.return_code).unwrap_or(-9999);
        let mut ebuf = [0u8; 512];
        let err_txt = match self.stderr.read(&mut ebuf) {
            Ok(n) => String::from_utf8_lossy(&ebuf[..n]).to_string(),
            Err(_) => String::new(),
        };
        format!("return_code={rc} stderr={err_txt:?}")
    }

    async fn exchange(&mut self, prefix: &str, payload: &str) -> Result<String> {
        let mut wire = String::with_capacity(prefix.len() + 1 + payload.len() + 1);
        wire.push_str(prefix);
        wire.push('\t');
        wire.push_str(&payload.replace(['\r', '\n'], " "));
        wire.push('\n');
        if let Err(e) = self.stdin.write_all(wire.as_bytes()).await {
            return Err(anyhow!(
                "write `{prefix}` to hirsel-places failed: {e} ({})",
                self.diag_child()
            ));
        }
        self.stdin.flush().await.ok();

        let mut line = String::new();
        let n = self.stdout.read_line(&mut line).await.with_context(|| {
            format!("read hirsel-places reply for `{prefix}` ({})", self.diag_child())
        })?;
        if n == 0 {
            return Err(anyhow!(
                "hirsel-places exited unexpectedly after `{prefix}` ({})",
                self.diag_child()
            ));
        }
        Ok(line)
    }

    pub async fn send_wm(&mut self, cmd: &str) -> Result<ScenePlan> {
        let line = self.exchange("WM", cmd.trim()).await?;
        let plan: ScenePlan = serde_json::from_str(line.trim()).with_context(|| {
            format!("parse hirsel-wm JSON: {} ({})", line.trim(), self.diag_child())
        })?;
        self.wm_latest = plan.clone();
        Ok(plan)
    }

    pub async fn send_wm2(&mut self, tab_fields: &[&str]) -> Result<ScenePlan> {
        let joined: Vec<String> = tab_fields.iter().map(|s| clean_field(s)).collect();
        let line = self.exchange("WM2", &joined.join("\t")).await?;
        let plan: ScenePlan = serde_json::from_str(line.trim()).with_context(|| {
            format!("parse hirsel-wm2 JSON: {} ({})", line.trim(), self.diag_child())
        })?;
        self.wm_latest = plan.clone();
        Ok(plan)
    }

    async fn hydrate_board_from_disk(&mut self) {
        let Ok(raw) = std::fs::read_to_string(BOARD_SNAPSHOT_PATH) else {
            return;
        };
        let Ok(saved) = serde_json::from_str::<BoardSnapshot>(&raw) else {
            return;
        };
        for c in &saved.cards {
            let cmd = format!(
                "PUT\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                clean_field(&c.id),
                clean_field(&c.kind),
                clean_field(&c.tone),
                c.x,
                c.y,
                c.w,
                c.h,
                clean_field(&c.title),
                clean_field(&c.body)
            );
            let _ = self.send_board_raw(&cmd, false).await;
        }
        for e in &saved.edges {
            let cmd = format!(
                "EDGE\t{}\t{}\t{}",
                clean_field(&e.from),
                clean_field(&e.to),
                clean_field(&e.label)
            );
            let _ = self.send_board_raw(&cmd, false).await;
        }
        let cam_cmd = format!(
            "CAM\t{}\t{}\t{}",
            saved.camera.cx, saved.camera.cy, saved.camera.zoom_pct
        );
        let _ = self.send_board_raw(&cam_cmd, false).await;
        info!(
            "Hydrated hirsel-board from {BOARD_SNAPSHOT_PATH}: cards={}, edges={}, zoom={}%",
            self.board_latest.cards.len(),
            self.board_latest.edges.len(),
            self.board_latest.camera.zoom_pct
        );
    }

    fn persist_board_to_disk(&self) {
        if let Ok(json) = serde_json::to_string_pretty(&self.board_latest) {
            if let Ok(mut f) = std::fs::File::create(BOARD_SNAPSHOT_PATH) {
                let _ = f.write_all(json.as_bytes()).and_then(|_| f.sync_all());
            }
        }
    }

    async fn send_board_raw(&mut self, cmd: &str, persist: bool) -> Result<BoardSnapshot> {
        let line = self.exchange("BOARD", cmd).await?;
        let snap: BoardSnapshot = serde_json::from_str(line.trim())
            .with_context(|| format!("parse hirsel-board JSON: {}", line.trim()))?;
        self.board_latest = snap.clone();
        if persist {
            self.persist_board_to_disk();
        }
        Ok(snap)
    }

    pub async fn board_reset(&mut self) -> Result<BoardSnapshot> {
        let _ = self.send_board_raw("RESET", false).await?;
        self.hydrate_board_from_disk().await;
        Ok(self.board_latest.clone())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn board_put_card(
        &mut self,
        id: &str,
        kind: &str,
        tone: &str,
        x: u64,
        y: u64,
        w: u64,
        h: u64,
        title: &str,
        body: &str,
    ) -> Result<BoardSnapshot> {
        let cmd = format!(
            "PUT\t{}\t{}\t{}\t{x}\t{y}\t{w}\t{h}\t{}\t{}",
            clean_field(id),
            clean_field(kind),
            clean_field(tone),
            clean_field(title),
            clean_field(body)
        );
        self.send_board_raw(&cmd, true).await
    }

    pub async fn board_move_card(&mut self, id: &str, x: u64, y: u64) -> Result<BoardSnapshot> {
        self.send_board_raw(&format!("MOVE\t{}\t{x}\t{y}", clean_field(id)), true)
            .await
    }

    pub async fn board_delete_card(&mut self, id: &str) -> Result<BoardSnapshot> {
        self.send_board_raw(&format!("DEL\t{}", clean_field(id)), true)
            .await
    }

    pub async fn board_link_cards(
        &mut self,
        from: &str,
        to: &str,
        label: &str,
    ) -> Result<BoardSnapshot> {
        self.send_board_raw(
            &format!(
                "EDGE\t{}\t{}\t{}",
                clean_field(from),
                clean_field(to),
                clean_field(label)
            ),
            true,
        )
        .await
    }

    pub async fn board_set_camera(
        &mut self,
        cx: u64,
        cy: u64,
        zoom_pct: u64,
    ) -> Result<BoardSnapshot> {
        self.send_board_raw(&format!("CAM\t{cx}\t{cy}\t{zoom_pct}"), true)
            .await
    }

    pub async fn send_agent(&mut self, cmd: &str) -> Result<serde_json::Value> {
        let line = self.exchange("AGENT", cmd).await?;
        let val: serde_json::Value = serde_json::from_str(line.trim())
            .with_context(|| format!("parse hirsel-agent JSON: {}", line.trim()))?;
        self.agent_latest = val.clone();
        Ok(val)
    }

    pub async fn agent_reset(&mut self) -> Result<serde_json::Value> {
        self.send_agent("RESET").await
    }
}
