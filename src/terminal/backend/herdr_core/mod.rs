//! Built-in `herdr-core` (`hc`) terminal backend, framed attach client, and
//! isolated server lifecycle manager.
//!
//! Speaks `herdr-core` protocol generation 1 over Unix domain sockets:
//! - Plain mode: newline-delimited JSON-RPC 2.0 for control calls and event subscriptions.
//! - Framed mode: `[channel u32 LE][kind u8][len u32 LE][payload]` after
//!   `hello { generation: 1, framed: true }` for multiplexed interactive PTY attach.
//!
//! Muqun isolates its managed `herdr-core` server under `HC_SESSION=muqun` with a
//! dedicated socket and state home so user-managed `hc` or legacy `herdr` sessions
//! are never disturbed.

use std::collections::{BTreeMap, HashMap};
use std::io::{self, BufRead, BufReader as StdBufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio::process::Command as TokioCommand;

use super::keys::{unknown_key, KeyBase, KeyChord, KeyboardVocabulary, NamedKey};
use super::{
    Agent, AgentStatus, BackendActivity, BackendActivityStream, BackendError, BackendFuture,
    BackendKind, BackendMetadata, CreateTab, CreateWorkspace, OutputFormat, Pane, PaneEnvVia,
    PaneId, PaneOutput, ReadPane, SendTextMode, SplitPane, StartAgent, StartedAgent, Tab, TabId,
    TerminalBackend, Workspace, WorkspaceId,
};
use crate::platform::runtimes::{self, RuntimeKind};
use crate::terminal::shell_word::shell_word;

pub const MUQUN_HC_SESSION: &str = "muqun";
pub const DEFAULT_WORKSPACE_ID: &str = "herdr-core";
pub const DEFAULT_WORKSPACE_LABEL: &str = "Herdr Core";
pub const PROTOCOL_GENERATION: u32 = 1;

const LABEL_WORKSPACE: &str = "muqun.workspace";
const LABEL_WORKSPACE_TITLE: &str = "muqun.workspace_label";
const LABEL_TAB: &str = "muqun.tab";
const LABEL_PANE_TITLE: &str = "muqun.label";
const LABEL_AGENT: &str = "muqun.agent";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const SERVER_START_TIMEOUT: Duration = Duration::from_secs(12);
const DEFAULT_COLS: u16 = 120;
const DEFAULT_ROWS: u16 = 36;
/// Unix `sockaddr_un::sun_path` safe budget on macOS (103 bytes) minus
/// `herdr-core`'s `.holder.<8hex>.sock` suffix overhead.
const MAX_SAFE_SOCKET_PATH: usize = 80;

static NEXT_RPC_ID: AtomicU64 = AtomicU64::new(1);

fn next_id() -> u64 {
    NEXT_RPC_ID.fetch_add(1, Ordering::Relaxed)
}

/// Framed wire protocol constants and helpers matching `herdr-core` generation 1.
pub mod wire {
    use std::io::{self, Read, Write};
    use tokio::io::{AsyncRead, AsyncReadExt};

    pub const HEADER: usize = 9;
    pub const MAX_PAYLOAD: usize = 16 << 20;

    /// JSON-RPC on channel 0, terminal bytes on attach channels.
    pub const DATA: u8 = 0;
    /// u32 LE: receiver consumed N bytes.
    pub const CREDIT: u8 = 1;
    /// Channel closed (JSON reason from core, empty from client).
    pub const CLOSE: u8 = 2;
    /// u16 LE cols, u16 LE rows.
    pub const RESIZE: u8 = 3;
    /// 1 byte: 1 = focused, 0 = unfocused.
    pub const FOCUS: u8 = 4;
    /// JSON display facts (`fg`, `bg`, `cursor`, `cell`).
    pub const FACTS: u8 = 5;
    /// Terminal-generated replies (DA1/DSR/etc.), not human input.
    pub const AUTOMATIC_INPUT: u8 = 6;

    pub fn encode(channel: u32, kind: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER + payload.len());
        out.extend_from_slice(&channel.to_le_bytes());
        out.push(kind);
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(payload);
        out
    }

    pub fn decode_header(h: &[u8; HEADER]) -> io::Result<(u32, u8, usize)> {
        let channel = u32::from_le_bytes([h[0], h[1], h[2], h[3]]);
        let kind = h[4];
        let len = u32::from_le_bytes([h[5], h[6], h[7], h[8]]) as usize;
        if len > MAX_PAYLOAD {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("herdr-core frame of {len} bytes exceeds {MAX_PAYLOAD}"),
            ));
        }
        Ok((channel, kind, len))
    }

    pub async fn read_frame_async(
        r: &mut (impl AsyncRead + Unpin),
    ) -> io::Result<Option<(u32, u8, Vec<u8>)>> {
        let mut header = [0u8; HEADER];
        match r.read_exact(&mut header).await {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e),
        }
        let (channel, kind, len) = decode_header(&header)?;
        let mut payload = vec![0u8; len];
        r.read_exact(&mut payload).await?;
        Ok(Some((channel, kind, payload)))
    }

    pub fn read_frame_sync(r: &mut impl Read) -> io::Result<Option<(u32, u8, Vec<u8>)>> {
        let mut header = [0u8; HEADER];
        let mut filled = 0;
        while filled < HEADER {
            match r.read(&mut header[filled..]) {
                Ok(0) if filled == 0 => return Ok(None),
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated herdr-core frame header",
                    ))
                }
                Ok(n) => filled += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        let (channel, kind, len) = decode_header(&header)?;
        let mut payload = vec![0u8; len];
        r.read_exact(&mut payload)?;
        Ok(Some((channel, kind, payload)))
    }

    pub fn write_frame_sync(
        w: &mut impl Write,
        channel: u32,
        kind: u8,
        payload: &[u8],
    ) -> io::Result<()> {
        let frame = encode(channel, kind, payload);
        w.write_all(&frame)?;
        w.flush()
    }
}

/// Resolve Muqun's isolated `herdr-core` socket path.
///
/// Honors `MUQUN_HERDR_CORE_SOCKET` when set and non-empty; otherwise picks a
/// short per-user Unix socket path that always leaves room for `herdr-core`'s
/// `.holder.<8hex>.sock` sibling path on both Linux and macOS.
pub fn default_socket_path() -> PathBuf {
    if let Ok(path) = std::env::var("MUQUN_HERDR_CORE_SOCKET") {
        let trimmed = path.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }

    #[cfg(unix)]
    {
        if let Some(run) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
            let candidate = PathBuf::from(run).join("muqun-hc.sock");
            if candidate.as_os_str().len() <= MAX_SAFE_SOCKET_PATH {
                return candidate;
            }
        }
        let uid = unsafe { libc::geteuid() };
        let run_user = PathBuf::from(format!("/run/user/{uid}"));
        if run_user.is_dir() {
            let candidate = run_user.join("muqun-hc.sock");
            if candidate.as_os_str().len() <= MAX_SAFE_SOCKET_PATH {
                return candidate;
            }
        }
    }

    if let Ok(state) = crate::platform::store::state_dir() {
        let candidate = state.join("hc.sock");
        if candidate.as_os_str().len() <= MAX_SAFE_SOCKET_PATH {
            return candidate;
        }
    }

    #[cfg(unix)]
    {
        let uid = unsafe { libc::geteuid() };
        PathBuf::from(format!("/tmp/muqun-hc-{uid}/hc.sock"))
    }
    #[cfg(not(unix))]
    {
        std::env::temp_dir().join("muqun-hc.sock")
    }
}

/// Isolated `XDG_STATE_HOME` for Muqun's managed `herdr-core` session.
pub fn default_state_home() -> PathBuf {
    crate::platform::store::state_dir()
        .unwrap_or_else(|_| std::env::temp_dir().join("muqun-gateway"))
        .join("herdr-core-state")
}

fn prepare_herdr_core_env_std(cmd: &mut StdCommand, socket: &Path, state_home: &Path) {
    for var in [
        "TMUX",
        "HERDR_SESSION",
        "HERDR_SOCKET_PATH",
        "HERDR_CLIENT_SOCKET_PATH",
        "HERDR_PANE_ID",
        "HERDR_TAB_ID",
        "HERDR_WORKSPACE_ID",
        "HERDR_ENV",
        "HC_TERMINAL_ID",
        "HC_SESSION",
        "HC_SOCKET",
    ] {
        cmd.env_remove(var);
    }
    cmd.env("HC_SESSION", MUQUN_HC_SESSION);
    cmd.env("HC_SOCKET", socket);
    cmd.env("XDG_STATE_HOME", state_home);
    if let Some(home) = dirs::home_dir() {
        cmd.current_dir(home);
    }
}

fn prepare_herdr_core_env_tokio(cmd: &mut TokioCommand, socket: &Path, state_home: &Path) {
    for var in [
        "TMUX",
        "HERDR_SESSION",
        "HERDR_SOCKET_PATH",
        "HERDR_CLIENT_SOCKET_PATH",
        "HERDR_PANE_ID",
        "HERDR_TAB_ID",
        "HERDR_WORKSPACE_ID",
        "HERDR_ENV",
        "HC_TERMINAL_ID",
        "HC_SESSION",
        "HC_SOCKET",
    ] {
        cmd.env_remove(var);
    }
    cmd.env("HC_SESSION", MUQUN_HC_SESSION);
    cmd.env("HC_SOCKET", socket);
    cmd.env("XDG_STATE_HOME", state_home);
    if let Some(home) = dirs::home_dir() {
        cmd.current_dir(home);
    }
}

fn ensure_private_parent(socket: &Path) -> io::Result<()> {
    if let Some(parent) = socket.parent() {
        std::fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    Ok(())
}

/// Ensure Muqun's managed `herdr-core` server is listening on `socket_path`
/// (or [`default_socket_path`] when `None`).
///
/// When `auto_install` is true and no `herdr-core` / `hc` binary is found locally,
/// automatically downloads and verifies the official release binary into Muqun's
/// managed runtimes directory before starting the server.
pub async fn ensure_server_running(
    socket_path: Option<&Path>,
    auto_install: bool,
) -> anyhow::Result<PathBuf> {
    let socket = socket_path
        .map(Path::to_path_buf)
        .unwrap_or_else(default_socket_path);

    #[cfg(unix)]
    if tokio::time::timeout(Duration::from_secs(1), UnixStream::connect(&socket))
        .await
        .is_ok_and(|res| res.is_ok())
    {
        return Ok(socket);
    }

    let binary = match runtimes::resolve_binary(RuntimeKind::HerdrCore, None) {
        Some(path) => path,
        None if auto_install && !cfg!(test) => {
            tracing::info!("herdr-core not found locally; installing managed runtime");
            let status = runtimes::install_managed(RuntimeKind::HerdrCore, None, None)
                .await
                .context("failed to install managed herdr-core runtime")?;
            status
                .binary_path
                .context("managed herdr-core installation succeeded without a binary path")?
        }
        None => {
            anyhow::bail!(
                "herdr-core binary not found (install via Settings → Plugins or `hc` on PATH)"
            );
        }
    };

    ensure_private_parent(&socket)
        .with_context(|| format!("failed to prepare socket dir for {}", socket.display()))?;
    let state_home = default_state_home();
    let _ = std::fs::create_dir_all(&state_home);

    // `herdr-core --json server status` triggers herdr-core's own race-free
    // core.lock/start.lock autostart with clean login-shell environment capture
    // and detached holder supervision.
    let mut cmd = TokioCommand::new(&binary);
    cmd.args(["--json", "server", "status"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    prepare_herdr_core_env_tokio(&mut cmd, &socket, &state_home);

    let output = tokio::time::timeout(SERVER_START_TIMEOUT, cmd.output())
        .await
        .context("timed out starting herdr-core server")?
        .with_context(|| format!("failed to invoke `{}`", binary.display()))?;

    #[cfg(unix)]
    if UnixStream::connect(&socket).await.is_ok() {
        return Ok(socket);
    }

    // Fallback to explicit `server start` if `server status` did not autostart.
    if !output.status.success() {
        let mut start_cmd = TokioCommand::new(&binary);
        start_cmd
            .args(["--json", "server", "start"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        prepare_herdr_core_env_tokio(&mut start_cmd, &socket, &state_home);
        let start_out = tokio::time::timeout(SERVER_START_TIMEOUT, start_cmd.output())
            .await
            .context("timed out running `herdr-core server start`")?
            .with_context(|| format!("failed to invoke `{}`", binary.display()))?;
        if !start_out.status.success() {
            let stderr = String::from_utf8_lossy(&start_out.stderr);
            anyhow::bail!("herdr-core server start failed: {}", stderr.trim());
        }
    }

    #[cfg(unix)]
    {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if UnixStream::connect(&socket).await.is_ok() {
                return Ok(socket);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        anyhow::bail!(
            "herdr-core did not become reachable at {}",
            socket.display()
        );
    }

    #[cfg(not(unix))]
    Ok(socket)
}

/// Synchronous counterpart of [`ensure_server_running`] for Desktop's blocking
/// terminal threads. Does not perform network downloads; resolves an already
/// installed (bundled, system, or managed) `herdr-core` binary and starts it
/// if the socket is not yet listening.
#[cfg(unix)]
pub fn ensure_server_running_sync(socket_path: Option<&Path>) -> io::Result<PathBuf> {
    let socket = socket_path
        .map(Path::to_path_buf)
        .unwrap_or_else(default_socket_path);

    if std::os::unix::net::UnixStream::connect(&socket).is_ok() {
        return Ok(socket);
    }

    let binary = runtimes::resolve_binary(RuntimeKind::HerdrCore, None).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "herdr-core binary not found on PATH or in managed runtimes",
        )
    })?;

    ensure_private_parent(&socket)?;
    let state_home = default_state_home();
    let _ = std::fs::create_dir_all(&state_home);

    let mut cmd = StdCommand::new(&binary);
    cmd.args(["--json", "server", "status"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    prepare_herdr_core_env_std(&mut cmd, &socket, &state_home);
    let status = cmd.status()?;

    if std::os::unix::net::UnixStream::connect(&socket).is_ok() {
        return Ok(socket);
    }

    if !status.success() {
        let mut start_cmd = StdCommand::new(&binary);
        start_cmd
            .args(["--json", "server", "start"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        prepare_herdr_core_env_std(&mut start_cmd, &socket, &state_home);
        let _ = start_cmd.status();
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if std::os::unix::net::UnixStream::connect(&socket).is_ok() {
            return Ok(socket);
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!(
            "herdr-core did not become reachable at {}",
            socket.display()
        ),
    ))
}

// ---------------------------------------------------------------------------
// Shared data structures matching herdr-core's JSON-RPC types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct HcDisplay {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cell: Option<[u32; 2]>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct HcStatus {
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct HcForeground {
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub pid: Option<u32>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct HcTerminal {
    pub address: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub argv: Vec<String>,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub last_cwd: Option<String>,
    #[serde(default)]
    pub keep: bool,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub signal: Option<i32>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default = "default_cols")]
    pub cols: u16,
    #[serde(default = "default_rows")]
    pub rows: u16,
    #[serde(default)]
    pub status: Option<HcStatus>,
    #[serde(default)]
    pub turn: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub full_screen: bool,
    #[serde(default)]
    pub foreground: Option<HcForeground>,
}

impl HcTerminal {
    pub fn is_live(&self) -> bool {
        self.state == "live"
    }

    pub fn effective_cwd(&self) -> Option<PathBuf> {
        self.foreground
            .as_ref()
            .and_then(|fg| fg.cwd.as_deref())
            .filter(|s| !s.is_empty())
            .or_else(|| self.last_cwd.as_deref().filter(|s| !s.is_empty()))
            .or_else(|| (!self.cwd.is_empty()).then_some(self.cwd.as_str()))
            .map(PathBuf::from)
    }

    pub fn foreground_command(&self) -> Option<String> {
        self.foreground
            .as_ref()
            .and_then(|fg| fg.command.as_deref().or(fg.name.as_deref()))
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| self.argv.first().cloned())
    }

    pub fn workspace_id(&self) -> String {
        self.labels
            .get(LABEL_WORKSPACE)
            .filter(|v| !v.is_empty())
            .cloned()
            .unwrap_or_else(|| DEFAULT_WORKSPACE_ID.to_owned())
    }

    pub fn workspace_label(&self) -> String {
        self.labels
            .get(LABEL_WORKSPACE_TITLE)
            .filter(|v| !v.is_empty())
            .cloned()
            .unwrap_or_else(|| {
                let ws = self.workspace_id();
                if ws == DEFAULT_WORKSPACE_ID {
                    DEFAULT_WORKSPACE_LABEL.to_owned()
                } else {
                    ws
                }
            })
    }

    pub fn tab_id(&self) -> String {
        self.labels
            .get(LABEL_TAB)
            .filter(|v| !v.is_empty())
            .cloned()
            .unwrap_or_else(|| self.address.clone())
    }

    pub fn display_label(&self) -> Option<String> {
        self.labels
            .get(LABEL_PANE_TITLE)
            .filter(|v| !v.is_empty())
            .cloned()
            .or_else(|| self.name.clone().filter(|v| !v.is_empty()))
            .or_else(|| (!self.title.is_empty()).then(|| self.title.clone()))
    }
}

fn default_cols() -> u16 {
    DEFAULT_COLS
}

fn default_rows() -> u16 {
    DEFAULT_ROWS
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct HcCloseReason {
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub signal: Option<i32>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct HcHelloResult {
    pub generation: u32,
    pub version: String,
    #[serde(default)]
    pub core: Option<HcCoreInfo>,
    #[serde(default)]
    pub framed: bool,
    #[serde(default)]
    pub features: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct HcCoreInfo {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct HcAttachResult {
    pub channel: u32,
    pub terminal: HcTerminal,
    #[serde(default)]
    pub automatic_input: bool,
}

// ---------------------------------------------------------------------------
// Async framed attach stream (used by Gateway /api/pty/ws & send_text)
// ---------------------------------------------------------------------------

#[cfg(unix)]
pub struct HcFramedAttach {
    pub channel: u32,
    pub terminal: HcTerminal,
    pub automatic_input: bool,
    reader: BufReader<tokio::net::unix::OwnedReadHalf>,
    writer: tokio::net::unix::OwnedWriteHalf,
    early_frames: std::collections::VecDeque<(u32, u8, Vec<u8>)>,
}

#[cfg(unix)]
impl HcFramedAttach {
    /// Connect to `herdr-core` on `socket_path`, switch to framed mode, and attach
    /// to `terminal_id`.
    pub async fn connect(
        socket_path: &Path,
        terminal_id: &str,
        cols: u16,
        rows: u16,
        history: usize,
        display: Option<HcDisplay>,
    ) -> anyhow::Result<Self> {
        let stream = UnixStream::connect(socket_path).await.with_context(|| {
            format!("failed to connect herdr-core at {}", socket_path.display())
        })?;
        let (read_half, mut writer) = stream.into_split();
        let mut reader = BufReader::new(read_half);

        // 1. Plain-mode `hello` requesting framed mode.
        let hello_id = next_id();
        let hello_req = json!({
            "jsonrpc": "2.0",
            "id": hello_id,
            "method": "hello",
            "params": {
                "generation": PROTOCOL_GENERATION,
                "framed": true,
            }
        });
        let mut line = serde_json::to_vec(&hello_req)?;
        line.push(b'\n');
        writer.write_all(&line).await?;
        writer.flush().await?;

        let mut reply_line = String::new();
        let n = reader.read_line(&mut reply_line).await?;
        anyhow::ensure!(n > 0, "herdr-core closed connection during framed hello");
        let hello_val: Value = serde_json::from_str(reply_line.trim())?;
        if let Some(err) = hello_val.get("error") {
            let msg = err["message"].as_str().unwrap_or("hello failed");
            anyhow::bail!("herdr-core hello refused: {msg}");
        }
        anyhow::ensure!(
            hello_val["result"]["framed"].as_bool() == Some(true),
            "herdr-core did not enter framed mode"
        );

        // 2. Framed `terminal.attach` on channel 0.
        let attach_id = next_id();
        let mut attach_params = json!({
            "terminal": terminal_id,
            "cols": cols.max(1),
            "rows": rows.max(1),
            "history": history,
            "observe": false,
        });
        if let Some(d) = display {
            attach_params["display"] = serde_json::to_value(d)?;
        }
        let attach_req = json!({
            "jsonrpc": "2.0",
            "id": attach_id,
            "method": "terminal.attach",
            "params": attach_params,
        });
        let frame = wire::encode(
            0,
            wire::DATA,
            serde_json::to_string(&attach_req)?.as_bytes(),
        );
        writer.write_all(&frame).await?;
        writer.flush().await?;

        let mut early_frames = std::collections::VecDeque::new();
        let attach_result: HcAttachResult = loop {
            let Some((ch, kind, payload)) = wire::read_frame_async(&mut reader).await? else {
                anyhow::bail!("herdr-core closed connection during terminal.attach");
            };
            if ch == 0 && kind == wire::DATA {
                let val: Value = serde_json::from_slice(&payload)?;
                if val.get("id").and_then(Value::as_u64) == Some(attach_id) {
                    if let Some(err) = val.get("error") {
                        let msg = err["message"].as_str().unwrap_or("attach failed");
                        anyhow::bail!("herdr-core terminal.attach refused: {msg}");
                    }
                    break serde_json::from_value(val["result"].clone())
                        .context("invalid terminal.attach result")?;
                }
            } else {
                early_frames.push_back((ch, kind, payload));
            }
        };

        Ok(Self {
            channel: attach_result.channel,
            terminal: attach_result.terminal,
            automatic_input: attach_result.automatic_input,
            reader,
            writer,
            early_frames,
        })
    }

    pub async fn read_next(&mut self) -> io::Result<Option<(u32, u8, Vec<u8>)>> {
        if let Some(frame) = self.early_frames.pop_front() {
            return Ok(Some(frame));
        }
        wire::read_frame_async(&mut self.reader).await
    }

    pub async fn send_input(&mut self, bytes: &[u8]) -> io::Result<()> {
        let frame = wire::encode(self.channel, wire::DATA, bytes);
        self.writer.write_all(&frame).await?;
        self.writer.flush().await
    }

    pub async fn send_automatic_input(&mut self, bytes: &[u8]) -> io::Result<()> {
        let kind = if self.automatic_input {
            wire::AUTOMATIC_INPUT
        } else {
            wire::DATA
        };
        let frame = wire::encode(self.channel, kind, bytes);
        self.writer.write_all(&frame).await?;
        self.writer.flush().await
    }

    pub async fn send_credit(&mut self, consumed: u32) -> io::Result<()> {
        if consumed == 0 {
            return Ok(());
        }
        let frame = wire::encode(self.channel, wire::CREDIT, &consumed.to_le_bytes());
        self.writer.write_all(&frame).await?;
        self.writer.flush().await
    }

    pub async fn send_resize(&mut self, cols: u16, rows: u16) -> io::Result<()> {
        let mut payload = [0u8; 4];
        payload[0..2].copy_from_slice(&cols.max(1).to_le_bytes());
        payload[2..4].copy_from_slice(&rows.max(1).to_le_bytes());
        let frame = wire::encode(self.channel, wire::RESIZE, &payload);
        self.writer.write_all(&frame).await?;
        self.writer.flush().await
    }

    pub async fn send_focus(&mut self, focused: bool) -> io::Result<()> {
        let frame = wire::encode(self.channel, wire::FOCUS, &[u8::from(focused)]);
        self.writer.write_all(&frame).await?;
        self.writer.flush().await
    }

    pub async fn send_facts(&mut self, display: &HcDisplay) -> io::Result<()> {
        let payload = serde_json::to_vec(display).map_err(io::Error::other)?;
        let frame = wire::encode(self.channel, wire::FACTS, &payload);
        self.writer.write_all(&frame).await?;
        self.writer.flush().await
    }

    pub async fn detach(&mut self) -> io::Result<()> {
        let frame = wire::encode(self.channel, wire::CLOSE, &[]);
        self.writer.write_all(&frame).await?;
        self.writer.flush().await
    }
}

#[cfg(unix)]
pub struct HcFramedParts {
    pub channel: u32,
    pub terminal: HcTerminal,
    pub automatic_input: bool,
    pub early_frames: std::collections::VecDeque<(u32, u8, Vec<u8>)>,
    pub reader: BufReader<tokio::net::unix::OwnedReadHalf>,
    pub writer: tokio::net::unix::OwnedWriteHalf,
}

#[cfg(unix)]
impl HcFramedAttach {
    pub fn into_split(self) -> HcFramedParts {
        HcFramedParts {
            channel: self.channel,
            terminal: self.terminal,
            automatic_input: self.automatic_input,
            early_frames: self.early_frames,
            reader: self.reader,
            writer: self.writer,
        }
    }
}

// ---------------------------------------------------------------------------
// Synchronous client & framed attach (used by Desktop terminal threads)
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[derive(Debug, Clone)]
pub struct HcSyncClient {
    socket_path: PathBuf,
}

#[cfg(unix)]
pub struct HcSyncAttach {
    pub channel: u32,
    pub terminal: HcTerminal,
    pub automatic_input: bool,
    pub early_frames: Vec<(u32, u8, Vec<u8>)>,
    pub reader: StdBufReader<std::os::unix::net::UnixStream>,
    pub writer: std::os::unix::net::UnixStream,
}

#[cfg(unix)]
impl HcSyncClient {
    pub fn new(socket_path: Option<PathBuf>) -> Self {
        Self {
            socket_path: socket_path.unwrap_or_else(default_socket_path),
        }
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn call(&self, method: &str, params: Value) -> io::Result<Value> {
        let mut stream = std::os::unix::net::UnixStream::connect(&self.socket_path)?;
        let _ = stream.set_read_timeout(Some(REQUEST_TIMEOUT));
        let _ = stream.set_write_timeout(Some(REQUEST_TIMEOUT));
        let id = next_id();
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let mut raw = serde_json::to_vec(&req).map_err(io::Error::other)?;
        raw.push(b'\n');
        stream.write_all(&raw)?;
        stream.flush()?;

        let mut reader = StdBufReader::new(stream);
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "herdr-core closed connection before replying",
            ));
        }
        let val: Value = serde_json::from_str(line.trim()).map_err(io::Error::other)?;
        if let Some(err) = val.get("error") {
            let msg = err["message"]
                .as_str()
                .unwrap_or("herdr-core request refused");
            return Err(io::Error::other(msg.to_owned()));
        }
        Ok(val["result"].clone())
    }

    pub fn list_live_terminals(&self) -> io::Result<Vec<HcTerminal>> {
        let result = self.call("terminal.list", json!({ "all": false }))?;
        let raw = result
            .get("terminals")
            .cloned()
            .unwrap_or_else(|| json!([]));
        let terms: Vec<HcTerminal> = serde_json::from_value(raw).map_err(io::Error::other)?;
        Ok(terms.into_iter().filter(HcTerminal::is_live).collect())
    }

    pub fn run_shell(
        &self,
        cwd: Option<&Path>,
        cols: u16,
        rows: u16,
        label: Option<&str>,
        display: Option<HcDisplay>,
    ) -> io::Result<HcTerminal> {
        let mut params = json!({
            "size": { "cols": cols.max(1), "rows": rows.max(1) },
            "keep": true,
        });
        if let Some(dir) = cwd {
            params["cwd"] = json!(dir.to_string_lossy());
        }
        if let Some(lbl) = label.filter(|s| !s.is_empty()) {
            params["labels"] = json!({ LABEL_PANE_TITLE: lbl });
        }
        if let Some(d) = display {
            params["display"] = serde_json::to_value(d).map_err(io::Error::other)?;
        }
        let result = self.call("terminal.run", params)?;
        let term_val = result
            .get("terminal")
            .cloned()
            .unwrap_or_else(|| result.clone());
        serde_json::from_value(term_val).map_err(io::Error::other)
    }

    pub fn kill_terminal(&self, terminal_id: &str) -> io::Result<()> {
        let _ = self.call("terminal.kill", json!({ "terminal": terminal_id }))?;
        Ok(())
    }

    pub fn read_terminal(&self, terminal_id: &str, lines: usize) -> io::Result<String> {
        let result = self.call(
            "terminal.read",
            json!({ "terminal": terminal_id, "lines": lines }),
        )?;
        Ok(result["text"].as_str().unwrap_or_default().to_owned())
    }

    pub fn send_input_raw(&self, terminal_id: &str, bytes: &[u8]) -> io::Result<()> {
        let mut attach = self.attach_framed(terminal_id, 80, 24, 0, None)?;
        wire::write_frame_sync(&mut attach.writer, attach.channel, wire::DATA, bytes)?;
        let _ = wire::write_frame_sync(&mut attach.writer, attach.channel, wire::CLOSE, &[]);
        Ok(())
    }

    pub fn attach_framed(
        &self,
        terminal_id: &str,
        cols: u16,
        rows: u16,
        history: usize,
        display: Option<HcDisplay>,
    ) -> io::Result<HcSyncAttach> {
        let stream = std::os::unix::net::UnixStream::connect(&self.socket_path)?;
        let _ = stream.set_read_timeout(Some(REQUEST_TIMEOUT));
        let _ = stream.set_write_timeout(Some(REQUEST_TIMEOUT));
        let mut writer = stream.try_clone()?;
        let mut reader = StdBufReader::new(stream);

        // 1. Plain `hello { framed: true }`.
        let hello_id = next_id();
        let hello_req = json!({
            "jsonrpc": "2.0",
            "id": hello_id,
            "method": "hello",
            "params": { "generation": PROTOCOL_GENERATION, "framed": true }
        });
        let mut line = serde_json::to_vec(&hello_req).map_err(io::Error::other)?;
        line.push(b'\n');
        writer.write_all(&line)?;
        writer.flush()?;

        let mut reply_line = String::new();
        let n = reader.read_line(&mut reply_line)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "herdr-core closed connection during framed hello",
            ));
        }
        let hello_val: Value = serde_json::from_str(reply_line.trim()).map_err(io::Error::other)?;
        if let Some(err) = hello_val.get("error") {
            let msg = err["message"].as_str().unwrap_or("hello refused");
            return Err(io::Error::other(msg.to_owned()));
        }
        if hello_val["result"]["framed"].as_bool() != Some(true) {
            return Err(io::Error::other("herdr-core did not enter framed mode"));
        }

        // 2. Framed `terminal.attach`.
        let attach_id = next_id();
        let mut attach_params = json!({
            "terminal": terminal_id,
            "cols": cols.max(1),
            "rows": rows.max(1),
            "history": history,
            "observe": false,
        });
        if let Some(d) = display {
            attach_params["display"] = serde_json::to_value(d).map_err(io::Error::other)?;
        }
        let attach_req = json!({
            "jsonrpc": "2.0",
            "id": attach_id,
            "method": "terminal.attach",
            "params": attach_params,
        });
        let req_bytes = serde_json::to_vec(&attach_req).map_err(io::Error::other)?;
        wire::write_frame_sync(&mut writer, 0, wire::DATA, &req_bytes)?;

        let mut early_frames = Vec::new();
        let attach_result: HcAttachResult = loop {
            let Some((ch, kind, payload)) = wire::read_frame_sync(&mut reader)? else {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "herdr-core closed connection during terminal.attach",
                ));
            };
            if ch == 0 && kind == wire::DATA {
                let val: Value = serde_json::from_slice(&payload).map_err(io::Error::other)?;
                if val.get("id").and_then(Value::as_u64) == Some(attach_id) {
                    if let Some(err) = val.get("error") {
                        let msg = err["message"].as_str().unwrap_or("attach failed");
                        return Err(io::Error::other(msg.to_owned()));
                    }
                    break serde_json::from_value(val["result"].clone())
                        .map_err(io::Error::other)?;
                }
            } else {
                early_frames.push((ch, kind, payload));
            }
        };

        // Clear timeouts for long-lived interactive streaming.
        let _ = reader.get_ref().set_read_timeout(None);
        let _ = writer.set_write_timeout(None);

        Ok(HcSyncAttach {
            channel: attach_result.channel,
            terminal: attach_result.terminal,
            automatic_input: attach_result.automatic_input,
            early_frames,
            reader,
            writer,
        })
    }
}

// ---------------------------------------------------------------------------
// Gateway TerminalBackend implementation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct HerdrCoreBackend {
    socket_path: PathBuf,
}

impl HerdrCoreBackend {
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self {
            socket_path: socket_path.into(),
        }
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value, BackendError> {
        let response = self
            .exchange(method, params)
            .await
            .map_err(|_| BackendError::Unavailable)?;

        if let Some(err) = response.get("error") {
            let code = err
                .get("data")
                .and_then(|d| d.get("code"))
                .and_then(Value::as_str)
                .or_else(|| err.get("code").and_then(Value::as_str))
                .map(str::to_owned);
            let message = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("herdr-core request refused")
                .to_owned();
            if matches!(code.as_deref(), Some("not_found" | "finished"))
                || message.to_ascii_lowercase().contains("not found")
            {
                return Err(BackendError::InvalidTarget("pane"));
            }
            return Err(BackendError::Refused { code, message });
        }

        Ok(response.get("result").cloned().unwrap_or(Value::Null))
    }

    async fn exchange(&self, method: &str, params: Value) -> anyhow::Result<Value> {
        #[cfg(unix)]
        {
            tokio::time::timeout(REQUEST_TIMEOUT, self.exchange_unix(method, params))
                .await
                .with_context(|| {
                    format!(
                        "herdr-core did not answer `{method}` within {}s",
                        REQUEST_TIMEOUT.as_secs()
                    )
                })?
        }
        #[cfg(not(unix))]
        {
            let _ = (method, params);
            anyhow::bail!("herdr-core Unix socket transport is unavailable on this platform")
        }
    }

    #[cfg(unix)]
    async fn exchange_unix(&self, method: &str, params: Value) -> anyhow::Result<Value> {
        let mut stream = UnixStream::connect(&self.socket_path)
            .await
            .with_context(|| {
                format!(
                    "failed to connect herdr-core {}",
                    self.socket_path.display()
                )
            })?;
        let id = next_id();
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let mut raw = serde_json::to_vec(&req)?;
        raw.push(b'\n');
        stream.write_all(&raw).await?;
        stream.flush().await?;

        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        let n = reader.read_line(&mut line).await?;
        anyhow::ensure!(n > 0 && !line.trim().is_empty(), "empty herdr-core reply");
        Ok(serde_json::from_str(line.trim())?)
    }

    pub async fn hello(&self) -> Result<HcHelloResult, BackendError> {
        let res = self
            .call(
                "hello",
                json!({ "generation": PROTOCOL_GENERATION, "framed": false }),
            )
            .await?;
        serde_json::from_value(res).map_err(|_| BackendError::InvalidResponse("hello"))
    }

    pub async fn list_live_terminals(&self) -> Result<Vec<HcTerminal>, BackendError> {
        let res = self.call("terminal.list", json!({ "all": false })).await?;
        let raw = res.get("terminals").cloned().unwrap_or_else(|| json!([]));
        let terms: Vec<HcTerminal> = serde_json::from_value(raw)
            .map_err(|_| BackendError::InvalidResponse("terminal list"))?;
        Ok(terms.into_iter().filter(HcTerminal::is_live).collect())
    }

    pub async fn run_terminal(
        &self,
        argv: Vec<String>,
        cwd: Option<&Path>,
        cols: Option<u16>,
        rows: Option<u16>,
        env: Option<&serde_json::Map<String, Value>>,
        labels: BTreeMap<String, String>,
    ) -> Result<HcTerminal, BackendError> {
        let mut params = json!({
            "keep": true,
            "size": {
                "cols": cols.unwrap_or(DEFAULT_COLS).max(1),
                "rows": rows.unwrap_or(DEFAULT_ROWS).max(1),
            }
        });
        if !argv.is_empty() {
            params["argv"] = json!(argv);
        }
        if let Some(dir) = cwd {
            params["cwd"] = json!(dir.to_string_lossy());
        }
        if !labels.is_empty() {
            params["labels"] = json!(labels);
        }
        if let Some(env_map) = env {
            let mut string_env = BTreeMap::new();
            for (k, v) in env_map {
                if let Some(s) = v.as_str() {
                    string_env.insert(k.clone(), s.to_owned());
                } else if !v.is_null() {
                    string_env.insert(k.clone(), v.to_string());
                }
            }
            if !string_env.is_empty() {
                params["env"] = json!(string_env);
            }
        }
        let res = self.call("terminal.run", params).await?;
        let term_val = res.get("terminal").cloned().unwrap_or(res);
        serde_json::from_value(term_val).map_err(|_| BackendError::InvalidResponse("terminal.run"))
    }

    fn terminal_to_pane(
        &self,
        term: &HcTerminal,
        history_identity: Option<String>,
        focused: bool,
    ) -> Pane {
        let status = term
            .status
            .as_ref()
            .map(|s| AgentStatus::parse(Some(&s.state)))
            .unwrap_or(AgentStatus::Unknown);
        let agent = term
            .labels
            .get(LABEL_AGENT)
            .filter(|v| !v.is_empty())
            .cloned();
        Pane {
            history_identity,
            id: PaneId::new(&term.address),
            terminal_id: Some(term.address.clone()),
            workspace_id: WorkspaceId::new(term.workspace_id()),
            tab_id: TabId::new(term.tab_id()),
            label: term.display_label(),
            terminal_title: (!term.title.is_empty()).then(|| term.title.clone()),
            cwd: term.effective_cwd(),
            focused,
            width: Some(u32::from(term.cols)),
            height: Some(u32::from(term.rows)),
            revision: Some(term.turn),
            foreground_command: term.foreground_command(),
            agent,
            agent_status: status,
            max_offset_from_bottom: None,
            viewport_rows: Some(u32::from(term.rows)),
            alternate_on: Some(term.full_screen),
            cursor_x: None,
            cursor_y: None,
            shell_pid: term.pid,
        }
    }

    async fn core_history_identity(&self) -> Option<String> {
        self.hello()
            .await
            .ok()
            .and_then(|h| h.core.map(|c| format!("herdr-core:{}", c.id)))
    }
}

fn translate_gateway_key(raw: &str) -> Result<String, BackendError> {
    let chord = KeyChord::parse(raw).ok_or_else(|| unknown_key(raw))?;
    let mut parts: Vec<&'static str> = Vec::with_capacity(4);
    if chord.ctrl {
        parts.push("ctrl");
    }
    if chord.alt {
        parts.push("alt");
    }
    if chord.shift {
        parts.push("shift");
    }
    let key = match chord.base {
        KeyBase::Named(named) => named.name().into_owned(),
        KeyBase::Char(c) => {
            let lower = c.to_ascii_lowercase();
            match lower {
                'a'..='z'
                | '0'..='9'
                | '`'
                | '['
                | ']'
                | ','
                | '='
                | '-'
                | '.'
                | '\''
                | ';'
                | '/' => lower.to_string(),
                '\\' => "backslash".to_owned(),
                _ => return Err(unknown_key(raw)),
            }
        }
    };
    if parts.is_empty() {
        Ok(key)
    } else {
        Ok(format!("{}+{key}", parts.join("+")))
    }
}

fn format_launch_command(command: &str, args: &[String], env: &BTreeMap<String, String>) -> String {
    let mut parts = Vec::with_capacity(env.len() + 1 + args.len());
    for (k, v) in env {
        parts.push(format!("{k}={}", shell_word(v)));
    }
    parts.push(shell_word(command));
    for arg in args {
        parts.push(shell_word(arg));
    }
    parts.join(" ")
}

fn translate_event_to_activity(event_val: &Value) -> Option<BackendActivity> {
    let params = event_val.get("params")?;
    let kind = params.get("type").and_then(Value::as_str)?;
    let terminal = params
        .get("terminal")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let data = params.get("data").cloned().unwrap_or_else(|| json!({}));

    let name = match kind {
        "status" | "turn" => "agent_state_changed",
        "created" | "finished" | "removed" | "lost" | "restarted" | "title" | "labels" | "size" => {
            "layout_updated"
        }
        _ => return None,
    };

    Some(BackendActivity {
        name: name.to_owned(),
        payload: json!({
            "event": name,
            "data": {
                "backend": "herdr-core",
                "type": kind,
                "pane_id": terminal,
                "terminal": terminal,
                "detail": data,
            }
        }),
    })
}

impl TerminalBackend for HerdrCoreBackend {
    fn metadata(&self) -> BackendFuture<'_, BackendMetadata> {
        Box::pin(async move {
            let hello = self.hello().await?;
            Ok(BackendMetadata {
                kind: BackendKind::HerdrCore,
                version: Some(hello.version),
                protocol: Some(u64::from(hello.generation)),
                compatibility_response: None,
            })
        })
    }

    fn activity_stream(&self) -> BackendFuture<'_, BackendActivityStream> {
        let socket_path = self.socket_path.clone();
        Box::pin(async move {
            #[cfg(not(unix))]
            {
                let _ = socket_path;
                return Err(BackendError::Unavailable);
            }
            #[cfg(unix)]
            {
                let mut stream = UnixStream::connect(&socket_path)
                    .await
                    .map_err(|_| BackendError::Unavailable)?;
                let sub_id = next_id();
                let req = json!({
                    "jsonrpc": "2.0",
                    "id": sub_id,
                    "method": "events.subscribe",
                    "params": {}
                });
                let mut raw = serde_json::to_vec(&req).map_err(|_| BackendError::Unavailable)?;
                raw.push(b'\n');
                stream
                    .write_all(&raw)
                    .await
                    .map_err(|_| BackendError::Unavailable)?;
                stream
                    .flush()
                    .await
                    .map_err(|_| BackendError::Unavailable)?;

                let mut reader = BufReader::new(stream);
                let mut first = String::new();
                let n = tokio::time::timeout(REQUEST_TIMEOUT, reader.read_line(&mut first))
                    .await
                    .map_err(|_| BackendError::Unavailable)?
                    .map_err(|_| BackendError::Unavailable)?;
                if n == 0 {
                    return Err(BackendError::Unavailable);
                }
                let reply: Value = serde_json::from_str(first.trim())
                    .map_err(|_| BackendError::InvalidResponse("events.subscribe"))?;
                if reply.get("error").is_some() {
                    return Err(BackendError::Unavailable);
                }

                let activity = async_stream::stream! {
                    let mut line = String::new();
                    loop {
                        line.clear();
                        match reader.read_line(&mut line).await {
                            Ok(0) => {
                                yield Err(BackendError::Unavailable);
                                break;
                            }
                            Ok(_) => {
                                let trimmed = line.trim();
                                if trimmed.is_empty() {
                                    continue;
                                }
                                let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                                    continue;
                                };
                                if val.get("method").and_then(Value::as_str) == Some("event") {
                                    if let Some(ev) = translate_event_to_activity(&val) {
                                        yield Ok(ev);
                                    }
                                } else if val.get("method").and_then(Value::as_str) == Some("missed") {
                                    yield Ok(BackendActivity {
                                        name: "layout_updated".to_owned(),
                                        payload: json!({
                                            "event": "layout_updated",
                                            "data": { "backend": "herdr-core", "type": "missed" }
                                        }),
                                    });
                                }
                            }
                            Err(_) => {
                                yield Err(BackendError::Unavailable);
                                break;
                            }
                        }
                    }
                };
                Ok(Box::pin(activity) as BackendActivityStream)
            }
        })
    }

    fn list_workspaces(&self) -> BackendFuture<'_, Vec<Workspace>> {
        Box::pin(async move {
            let terminals = self.list_live_terminals().await?;
            if terminals.is_empty() {
                return Ok(vec![Workspace {
                    id: WorkspaceId::new(DEFAULT_WORKSPACE_ID),
                    number: Some(1),
                    label: DEFAULT_WORKSPACE_LABEL.to_owned(),
                    focused: true,
                    active_tab_id: None,
                    tab_count: Some(0),
                    pane_count: Some(0),
                    agent_status: AgentStatus::Unknown,
                    repo_root: None,
                    checkout_path: None,
                }]);
            }

            let mut order: Vec<String> = Vec::new();
            let mut grouped: HashMap<String, Vec<&HcTerminal>> = HashMap::new();
            for term in &terminals {
                let ws_id = term.workspace_id();
                if !grouped.contains_key(&ws_id) {
                    order.push(ws_id.clone());
                }
                grouped.entry(ws_id).or_default().push(term);
            }

            let mut workspaces = Vec::with_capacity(order.len());
            for (idx, ws_id) in order.into_iter().enumerate() {
                let members = &grouped[&ws_id];
                let label = members
                    .first()
                    .map(|t| t.workspace_label())
                    .unwrap_or_else(|| ws_id.clone());
                let mut tab_ids = std::collections::HashSet::new();
                for t in members {
                    tab_ids.insert(t.tab_id());
                }
                let active_tab_id = members.first().map(|t| TabId::new(t.tab_id()));
                let agent_status = members
                    .iter()
                    .filter_map(|t| t.status.as_ref())
                    .map(|s| AgentStatus::parse(Some(&s.state)))
                    .find(|s| *s != AgentStatus::Unknown)
                    .unwrap_or(AgentStatus::Unknown);
                let checkout_path = members.first().and_then(|t| t.effective_cwd());
                workspaces.push(Workspace {
                    id: WorkspaceId::new(ws_id),
                    number: Some((idx + 1) as u32),
                    label,
                    focused: idx == 0,
                    active_tab_id,
                    tab_count: Some(u32::try_from(tab_ids.len()).unwrap_or(u32::MAX)),
                    pane_count: Some(u32::try_from(members.len()).unwrap_or(u32::MAX)),
                    agent_status,
                    repo_root: None,
                    checkout_path,
                });
            }
            Ok(workspaces)
        })
    }

    fn list_tabs(&self) -> BackendFuture<'_, Vec<Tab>> {
        Box::pin(async move {
            let terminals = self.list_live_terminals().await?;
            let mut order: Vec<(String, String)> = Vec::new();
            let mut grouped: HashMap<(String, String), Vec<&HcTerminal>> = HashMap::new();
            for term in &terminals {
                let key = (term.workspace_id(), term.tab_id());
                if !grouped.contains_key(&key) {
                    order.push(key.clone());
                }
                grouped.entry(key).or_default().push(term);
            }
            let mut tabs = Vec::with_capacity(order.len());
            for (idx, (ws_id, tab_id)) in order.into_iter().enumerate() {
                let members = &grouped[&(ws_id.clone(), tab_id.clone())];
                let first = members[0];
                let label = first
                    .display_label()
                    .unwrap_or_else(|| first.address.clone());
                tabs.push(Tab {
                    id: TabId::new(tab_id),
                    workspace_id: WorkspaceId::new(ws_id),
                    label,
                    focused: idx == 0,
                    active_pane_id: Some(PaneId::new(&first.address)),
                    pane_count: Some(u32::try_from(members.len()).unwrap_or(u32::MAX)),
                });
            }
            Ok(tabs)
        })
    }

    fn list_panes(&self) -> BackendFuture<'_, Vec<Pane>> {
        Box::pin(async move {
            let history_identity = self.core_history_identity().await;
            let terminals = self.list_live_terminals().await?;
            Ok(terminals
                .iter()
                .enumerate()
                .map(|(idx, t)| self.terminal_to_pane(t, history_identity.clone(), idx == 0))
                .collect())
        })
    }

    fn list_panes_for_liveness(&self) -> BackendFuture<'_, Vec<Pane>> {
        Box::pin(async move {
            let terminals = self.list_live_terminals().await?;
            Ok(terminals
                .iter()
                .enumerate()
                .map(|(idx, t)| self.terminal_to_pane(t, None, idx == 0))
                .collect())
        })
    }

    fn list_agents(&self) -> BackendFuture<'_, Vec<Agent>> {
        Box::pin(async move {
            let terminals = self.list_live_terminals().await?;
            let mut agents = Vec::new();
            for term in terminals {
                let status = term
                    .status
                    .as_ref()
                    .map(|s| AgentStatus::parse(Some(&s.state)))
                    .unwrap_or(AgentStatus::Unknown);
                let explicit_kind = term.labels.get(LABEL_AGENT).cloned();
                if explicit_kind.is_none() && status == AgentStatus::Unknown {
                    continue;
                }
                let kind = explicit_kind.or_else(|| term.foreground_command());
                let pending_user_input = (status == AgentStatus::Blocked).then_some(true);
                agents.push(Agent {
                    conversation_id: None,
                    instance_id: Some(format!("hc:{}", term.address)),
                    target: term.address.clone(),
                    pane_id: PaneId::new(&term.address),
                    workspace_id: Some(WorkspaceId::new(term.workspace_id())),
                    tab_id: Some(TabId::new(term.tab_id())),
                    kind: kind.clone(),
                    display_agent: kind,
                    status,
                    state_change_seq: Some(term.turn),
                    shell_pid: term.pid,
                    pending_user_input,
                });
            }
            Ok(agents)
        })
    }

    fn get_pane<'a>(&'a self, id: &'a PaneId) -> BackendFuture<'a, Pane> {
        Box::pin(async move {
            let history_identity = self.core_history_identity().await;
            let res = self
                .call("terminal.get", json!({ "terminal": id.as_str() }))
                .await?;
            let term: HcTerminal =
                serde_json::from_value(res).map_err(|_| BackendError::InvalidResponse("pane"))?;
            if !term.is_live() {
                return Err(BackendError::InvalidTarget("pane"));
            }
            Ok(self.terminal_to_pane(&term, history_identity, true))
        })
    }

    fn get_agent<'a>(&'a self, target: &'a str) -> BackendFuture<'a, Agent> {
        Box::pin(async move {
            let agents = self.list_agents().await?;
            agents
                .into_iter()
                .find(|a| a.target == target || a.pane_id.as_str() == target)
                .ok_or(BackendError::InvalidTarget("agent"))
        })
    }

    fn read_pane<'a>(&'a self, request: &'a ReadPane) -> BackendFuture<'a, PaneOutput> {
        Box::pin(async move {
            let lines = match request.source {
                super::OutputSource::Visible => 0,
                super::OutputSource::Recent
                | super::OutputSource::RecentUnwrapped
                | super::OutputSource::Detection => request.lines as usize,
            };
            let res = self
                .call(
                    "terminal.read",
                    json!({
                        "terminal": request.pane_id.as_str(),
                        "lines": lines,
                    }),
                )
                .await?;
            let text = res
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            // Note: `terminal.read` returns plain text; ANSI format requests get
            // the same clean screen/history text (matching `MuqunTermBackend` / `herdr`).
            let _ = OutputFormat::Ansi;
            Ok(PaneOutput {
                text,
                revision: None,
                range: None,
            })
        })
    }

    fn create_workspace<'a>(
        &'a self,
        request: &'a CreateWorkspace,
    ) -> BackendFuture<'a, Workspace> {
        Box::pin(async move {
            let ws_id = format!("ws-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
            let label = request
                .label
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(DEFAULT_WORKSPACE_LABEL)
                .to_owned();
            let mut labels = BTreeMap::new();
            labels.insert(LABEL_WORKSPACE.to_owned(), ws_id.clone());
            labels.insert(LABEL_WORKSPACE_TITLE.to_owned(), label.clone());
            let term = self
                .run_terminal(
                    Vec::new(),
                    request.cwd.as_deref(),
                    None,
                    None,
                    request.env.as_ref(),
                    labels,
                )
                .await?;
            Ok(Workspace {
                id: WorkspaceId::new(ws_id),
                number: None,
                label,
                focused: request.focus,
                active_tab_id: Some(TabId::new(term.tab_id())),
                tab_count: Some(1),
                pane_count: Some(1),
                agent_status: AgentStatus::Unknown,
                repo_root: None,
                checkout_path: term.effective_cwd(),
            })
        })
    }

    fn focus_workspace<'a>(&'a self, id: &'a WorkspaceId) -> BackendFuture<'a, ()> {
        Box::pin(async move {
            let workspaces = self.list_workspaces().await?;
            if workspaces.iter().any(|w| &w.id == id) {
                Ok(())
            } else {
                Err(BackendError::InvalidTarget("workspace"))
            }
        })
    }

    fn rename_workspace<'a>(
        &'a self,
        id: &'a WorkspaceId,
        label: &'a str,
    ) -> BackendFuture<'a, ()> {
        Box::pin(async move {
            let terminals = self.list_live_terminals().await?;
            let matching: Vec<_> = terminals
                .into_iter()
                .filter(|t| t.workspace_id() == id.as_str())
                .collect();
            if matching.is_empty() {
                return Err(BackendError::InvalidTarget("workspace"));
            }
            for term in matching {
                let _ = self
                    .call(
                        "terminal.label",
                        json!({
                            "terminal": term.address,
                            "labels": { LABEL_WORKSPACE_TITLE: label }
                        }),
                    )
                    .await?;
            }
            Ok(())
        })
    }

    fn close_workspace<'a>(&'a self, id: &'a WorkspaceId) -> BackendFuture<'a, ()> {
        Box::pin(async move {
            let terminals = self.list_live_terminals().await?;
            let matching: Vec<_> = terminals
                .into_iter()
                .filter(|t| t.workspace_id() == id.as_str())
                .collect();
            if matching.is_empty() {
                return Err(BackendError::InvalidTarget("workspace"));
            }
            for term in matching {
                let _ = self
                    .call("terminal.kill", json!({ "terminal": term.address }))
                    .await;
            }
            Ok(())
        })
    }

    fn create_tab<'a>(&'a self, request: &'a CreateTab) -> BackendFuture<'a, Tab> {
        Box::pin(async move {
            let ws_id = request
                .workspace_id
                .as_ref()
                .map(|w| w.as_str().to_owned())
                .unwrap_or_else(|| DEFAULT_WORKSPACE_ID.to_owned());
            let mut labels = BTreeMap::new();
            labels.insert(LABEL_WORKSPACE.to_owned(), ws_id.clone());
            if let Some(lbl) = request.label.as_deref().filter(|s| !s.is_empty()) {
                labels.insert(LABEL_PANE_TITLE.to_owned(), lbl.to_owned());
            }
            let term = self
                .run_terminal(
                    Vec::new(),
                    request.cwd.as_deref(),
                    None,
                    None,
                    request.env.as_ref(),
                    labels,
                )
                .await?;
            Ok(Tab {
                id: TabId::new(term.tab_id()),
                workspace_id: WorkspaceId::new(ws_id),
                label: term.display_label().unwrap_or_else(|| term.address.clone()),
                focused: request.focus,
                active_pane_id: Some(PaneId::new(&term.address)),
                pane_count: Some(1),
            })
        })
    }

    fn focus_tab<'a>(&'a self, id: &'a TabId) -> BackendFuture<'a, ()> {
        Box::pin(async move {
            let tabs = self.list_tabs().await?;
            if tabs.iter().any(|t| &t.id == id) {
                Ok(())
            } else {
                Err(BackendError::InvalidTarget("tab"))
            }
        })
    }

    fn rename_tab<'a>(&'a self, id: &'a TabId, label: &'a str) -> BackendFuture<'a, ()> {
        Box::pin(async move {
            let terminals = self.list_live_terminals().await?;
            let matching: Vec<_> = terminals
                .into_iter()
                .filter(|t| t.tab_id() == id.as_str())
                .collect();
            if matching.is_empty() {
                return Err(BackendError::InvalidTarget("tab"));
            }
            for term in matching {
                let _ = self
                    .call(
                        "terminal.label",
                        json!({
                            "terminal": term.address,
                            "labels": { LABEL_PANE_TITLE: label }
                        }),
                    )
                    .await?;
            }
            Ok(())
        })
    }

    fn close_tab<'a>(&'a self, id: &'a TabId) -> BackendFuture<'a, ()> {
        Box::pin(async move {
            let terminals = self.list_live_terminals().await?;
            let matching: Vec<_> = terminals
                .into_iter()
                .filter(|t| t.tab_id() == id.as_str())
                .collect();
            if matching.is_empty() {
                return Err(BackendError::InvalidTarget("tab"));
            }
            for term in matching {
                let _ = self
                    .call("terminal.kill", json!({ "terminal": term.address }))
                    .await;
            }
            Ok(())
        })
    }

    fn focus_pane<'a>(&'a self, id: &'a PaneId) -> BackendFuture<'a, ()> {
        Box::pin(async move {
            let _ = self.get_pane(id).await?;
            Ok(())
        })
    }

    fn rename_pane<'a>(&'a self, id: &'a PaneId, label: &'a str) -> BackendFuture<'a, ()> {
        Box::pin(async move {
            let _ = self
                .call(
                    "terminal.label",
                    json!({
                        "terminal": id.as_str(),
                        "labels": { LABEL_PANE_TITLE: label }
                    }),
                )
                .await?;
            Ok(())
        })
    }

    fn close_pane<'a>(&'a self, id: &'a PaneId) -> BackendFuture<'a, ()> {
        Box::pin(async move {
            let _ = self
                .call("terminal.kill", json!({ "terminal": id.as_str() }))
                .await?;
            Ok(())
        })
    }

    fn split_pane<'a>(&'a self, request: &'a SplitPane) -> BackendFuture<'a, Pane> {
        Box::pin(async move {
            let existing = self.get_pane(&request.pane_id).await?;
            let mut labels = BTreeMap::new();
            labels.insert(
                LABEL_WORKSPACE.to_owned(),
                existing.workspace_id.as_str().to_owned(),
            );
            labels.insert(LABEL_TAB.to_owned(), existing.tab_id.as_str().to_owned());
            let cwd = request.cwd.as_deref().or(existing.cwd.as_deref());
            let term = self
                .run_terminal(Vec::new(), cwd, None, None, request.env.as_ref(), labels)
                .await?;
            let history_identity = self.core_history_identity().await;
            Ok(self.terminal_to_pane(&term, history_identity, true))
        })
    }

    fn send_text<'a>(
        &'a self,
        id: &'a PaneId,
        text: &'a str,
        mode: SendTextMode,
    ) -> BackendFuture<'a, ()> {
        Box::pin(async move {
            if text.is_empty() {
                return Ok(());
            }
            #[cfg(not(unix))]
            {
                let _ = (id, text, mode);
                return Err(BackendError::Unavailable);
            }
            #[cfg(unix)]
            {
                // Write directly via a short-lived framed attach stream so we do
                // NOT implicitly press Enter (unlike `terminal.send`).
                let pane = self.get_pane(id).await?;
                let cols = pane.width.unwrap_or(u32::from(DEFAULT_COLS)) as u16;
                let rows = pane.height.unwrap_or(u32::from(DEFAULT_ROWS)) as u16;
                let mut attach =
                    HcFramedAttach::connect(&self.socket_path, id.as_str(), cols, rows, 0, None)
                        .await
                        .map_err(|_| BackendError::Unavailable)?;
                let payload = match mode {
                    SendTextMode::Paste if text.contains('\n') || text.contains('\r') => {
                        let mut buf = Vec::with_capacity(text.len() + 12);
                        buf.extend_from_slice(b"\x1b[200~");
                        buf.extend_from_slice(text.as_bytes());
                        buf.extend_from_slice(b"\x1b[201~");
                        buf
                    }
                    SendTextMode::Paste | SendTextMode::Keys => text.as_bytes().to_vec(),
                };
                attach
                    .send_input(&payload)
                    .await
                    .map_err(|_| BackendError::Unavailable)?;
                let _ = attach.detach().await;
                Ok(())
            }
        })
    }

    fn send_keys<'a>(&'a self, id: &'a PaneId, keys: &'a [String]) -> BackendFuture<'a, ()> {
        Box::pin(async move {
            if keys.is_empty() {
                return Ok(());
            }
            let mut translated = Vec::with_capacity(keys.len());
            for raw in keys {
                translated.push(translate_gateway_key(raw)?);
            }
            let _ = self
                .call(
                    "terminal.keys",
                    json!({
                        "terminal": id.as_str(),
                        "keys": translated,
                    }),
                )
                .await?;
            Ok(())
        })
    }

    fn keyboard<'a>(
        &'a self,
        _metadata: &'a BackendMetadata,
    ) -> BackendFuture<'a, Option<KeyboardVocabulary>> {
        Box::pin(async move { Ok(Some(KeyboardVocabulary::new(&NamedKey::ALL, true))) })
    }

    fn focus_agent<'a>(&'a self, target: &'a str) -> BackendFuture<'a, ()> {
        Box::pin(async move {
            let pane_id = PaneId::new(target);
            self.focus_pane(&pane_id).await
        })
    }

    fn prompt_agent<'a>(&'a self, target: &'a str, text: &'a str) -> BackendFuture<'a, ()> {
        Box::pin(async move {
            let _ = self
                .call(
                    "terminal.send",
                    json!({
                        "terminal": target,
                        "text": text,
                        "force": true,
                    }),
                )
                .await?;
            Ok(())
        })
    }

    fn needs_submit_keypress(&self) -> BackendFuture<'_, bool> {
        // `terminal.send` already pastes and submits Enter cleanly.
        Box::pin(async { Ok(false) })
    }

    fn start_agent<'a>(&'a self, request: &'a StartAgent) -> BackendFuture<'a, StartedAgent> {
        Box::pin(async move {
            let executable = request
                .executable
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|| request.command.clone());
            let launch_line = format_launch_command(&executable, &request.args, &request.env);
            let _ = self
                .call(
                    "terminal.label",
                    json!({
                        "terminal": request.pane_id.as_str(),
                        "labels": { LABEL_AGENT: request.kind }
                    }),
                )
                .await;
            let _ = self
                .call(
                    "terminal.send",
                    json!({
                        "terminal": request.pane_id.as_str(),
                        "text": launch_line,
                        "force": true,
                    }),
                )
                .await?;
            let mut argv = Vec::with_capacity(1 + request.args.len());
            argv.push(executable);
            argv.extend(request.args.clone());
            Ok(StartedAgent {
                target: Some(request.pane_id.as_str().to_owned()),
                instance_id: Some(format!("hc:{}", request.pane_id.as_str())),
                argv: Some(argv),
                env_applied: true,
            })
        })
    }

    fn applies_pane_env(&self, _via: PaneEnvVia) -> BackendFuture<'_, bool> {
        // `terminal.run` natively accepts an `env` map.
        Box::pin(async { Ok(true) })
    }

    fn probe_reachable(&self) -> BackendFuture<'_, bool> {
        Box::pin(async move { Ok(self.hello().await.is_ok()) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_keys_translate_to_herdr_core_names() {
        assert_eq!(translate_gateway_key("enter").unwrap(), "enter");
        assert_eq!(translate_gateway_key("escape").unwrap(), "esc");
        assert_eq!(translate_gateway_key("ctrl+c").unwrap(), "ctrl+c");
        assert_eq!(translate_gateway_key("alt+x").unwrap(), "alt+x");
        assert_eq!(translate_gateway_key("shift+tab").unwrap(), "shift+tab");
        assert_eq!(translate_gateway_key("ctrl+alt+f5").unwrap(), "ctrl+alt+f5");
        assert_eq!(translate_gateway_key("backspace").unwrap(), "backspace");
        assert_eq!(translate_gateway_key("pageup").unwrap(), "pageup");
        assert!(translate_gateway_key("BogusKey").is_err());
    }

    #[test]
    fn wire_frame_roundtrip_preserves_header_and_payload() {
        let encoded = wire::encode(7, wire::DATA, b"hello world");
        let mut cursor = std::io::Cursor::new(encoded);
        let decoded = wire::read_frame_sync(&mut cursor).unwrap().unwrap();
        assert_eq!(decoded, (7, wire::DATA, b"hello world".to_vec()));
        assert!(wire::read_frame_sync(&mut cursor).unwrap().is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn backend_and_framed_attach_roundtrip_against_mock_herdr_core() {
        use tokio::net::UnixListener;

        let dir = std::env::temp_dir().join(format!("muqun-hc-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("hc.sock");
        let listener = UnixListener::bind(&sock).unwrap();

        let server = tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let (read_half, mut write_half) = stream.into_split();
                    let mut reader = BufReader::new(read_half);
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let req: Value = serde_json::from_str(line.trim()).unwrap();
                    let id = req["id"].clone();
                    let method = req["method"].as_str().unwrap_or("");
                    match method {
                        "hello" => {
                            let framed = req["params"]["framed"].as_bool().unwrap_or(false);
                            let reply = json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "generation": 1,
                                    "version": "0.1.22",
                                    "core": { "id": "core-123", "name": "test-host" },
                                    "framed": framed,
                                    "features": ["framed", "attach", "automatic_input"],
                                }
                            });
                            write_half
                                .write_all(format!("{reply}\n").as_bytes())
                                .await
                                .unwrap();
                            if framed {
                                if let Ok(Some((0, wire::DATA, payload))) =
                                    wire::read_frame_async(&mut reader).await
                                {
                                    let areq: Value = serde_json::from_slice(&payload).unwrap();
                                    let areply = json!({
                                        "jsonrpc": "2.0",
                                        "id": areq["id"],
                                        "result": {
                                            "channel": 1,
                                            "automatic_input": true,
                                            "terminal": {
                                                "address": "t1",
                                                "state": "live",
                                                "cwd": "/tmp",
                                                "cols": 80,
                                                "rows": 24
                                            }
                                        }
                                    });
                                    write_half
                                        .write_all(&wire::encode(
                                            0,
                                            wire::DATA,
                                            areply.to_string().as_bytes(),
                                        ))
                                        .await
                                        .unwrap();
                                    write_half
                                        .write_all(&wire::encode(1, wire::DATA, b"prompt$ "))
                                        .await
                                        .unwrap();
                                    // Echo one input frame back, then wait for CLOSE.
                                    if let Ok(Some((1, wire::DATA, inp))) =
                                        wire::read_frame_async(&mut reader).await
                                    {
                                        write_half
                                            .write_all(&wire::encode(1, wire::DATA, &inp))
                                            .await
                                            .unwrap();
                                    }
                                    let _ = write_half
                                        .write_all(&wire::encode(
                                            1,
                                            wire::CLOSE,
                                            br#"{"reason":"exited","exit_code":0}"#,
                                        ))
                                        .await;
                                }
                            }
                        }
                        "terminal.list" => {
                            let reply = json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "terminals": [{
                                        "address": "t1",
                                        "state": "live",
                                        "cwd": "/tmp",
                                        "cols": 100,
                                        "rows": 30,
                                        "title": "zsh",
                                        "labels": { "muqun.label": "Main Shell" }
                                    }]
                                }
                            });
                            write_half
                                .write_all(format!("{reply}\n").as_bytes())
                                .await
                                .unwrap();
                        }
                        "terminal.read" => {
                            let reply = json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": { "text": "hello from hc", "complete": true, "how": "screen" }
                            });
                            write_half
                                .write_all(format!("{reply}\n").as_bytes())
                                .await
                                .unwrap();
                        }
                        _ => {}
                    }
                });
            }
        });

        let backend = HerdrCoreBackend::new(&sock);
        let meta = backend.metadata().await.unwrap();
        assert_eq!(meta.kind, BackendKind::HerdrCore);
        assert_eq!(meta.version.as_deref(), Some("0.1.22"));

        let panes = backend.list_panes_for_liveness().await.unwrap();
        assert_eq!(panes.len(), 1);
        assert_eq!(panes[0].id.as_str(), "t1");
        assert_eq!(panes[0].label.as_deref(), Some("Main Shell"));

        let out = backend
            .read_pane(&ReadPane {
                pane_id: PaneId::new("t1"),
                source: super::super::OutputSource::Visible,
                format: OutputFormat::Text,
                lines: 0,
                start: None,
                end: None,
            })
            .await
            .unwrap();
        assert_eq!(out.text, "hello from hc");

        let mut attach = HcFramedAttach::connect(&sock, "t1", 80, 24, 100, None)
            .await
            .unwrap();
        assert_eq!(attach.channel, 1);
        let first = attach.read_next().await.unwrap().unwrap();
        assert_eq!(first, (1, wire::DATA, b"prompt$ ".to_vec()));
        attach.send_input(b"ls\r").await.unwrap();
        let echoed = attach.read_next().await.unwrap().unwrap();
        assert_eq!(echoed, (1, wire::DATA, b"ls\r".to_vec()));
        let closed = attach.read_next().await.unwrap().unwrap();
        assert_eq!(closed.1, wire::CLOSE);
        let reason: HcCloseReason = serde_json::from_slice(&closed.2).unwrap();
        assert_eq!(reason.exit_code, Some(0));

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "requires a real herdr-core binary via MUQUN_TEST_HERDR_CORE_BIN"]
    async fn live_herdr_core_end_to_end_lifecycle_and_reattach() {
        let bin = std::env::var("MUQUN_TEST_HERDR_CORE_BIN")
            .expect("set MUQUN_TEST_HERDR_CORE_BIN to a real herdr-core binary");
        let dir = std::env::temp_dir().join(format!("muqun-hc-live-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("hc.sock");
        let state_home = dir.join("state");
        std::fs::create_dir_all(&state_home).unwrap();

        let mut cmd = TokioCommand::new(&bin);
        cmd.args(["--json", "server", "start"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        prepare_herdr_core_env_tokio(&mut cmd, &sock, &state_home);
        let out = cmd.output().await.unwrap();
        assert!(
            out.status.success(),
            "herdr-core server start failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        let backend = HerdrCoreBackend::new(&sock);
        let meta = backend.metadata().await.unwrap();
        assert_eq!(meta.kind, BackendKind::HerdrCore);
        assert_eq!(meta.protocol, Some(1));
        assert!(meta.version.is_some());

        // Spawn a real interactive shell via TerminalBackend::create_tab
        let tab = backend
            .create_tab(&CreateTab {
                workspace_id: None,
                cwd: Some(PathBuf::from("/tmp")),
                label: Some("Live E2E".into()),
                focus: true,
                env: None,
            })
            .await
            .unwrap();
        let pane_id = tab.active_pane_id.expect("pane id");

        // Attach via HcFramedAttach, send command + resize, verify live output
        let mut attach = HcFramedAttach::connect(
            &sock,
            pane_id.as_str(),
            96,
            28,
            0,
            Some(HcDisplay {
                fg: Some("#e5e5e5".into()),
                bg: Some("#1c1c1c".into()),
                cursor: Some("#ff5500".into()),
                cell: Some([8, 17]),
            }),
        )
        .await
        .unwrap();
        attach.send_resize(104, 31).await.unwrap();
        attach
            .send_input(b"printf 'LIVE_HC_E2E_OK '; stty size\r")
            .await
            .unwrap();

        let mut collected = String::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(500), attach.read_next()).await {
                Ok(Ok(Some((ch, wire::DATA, bytes)))) if ch == attach.channel => {
                    let _ = attach.send_credit(bytes.len() as u32).await;
                    collected.push_str(&String::from_utf8_lossy(&bytes));
                    if collected.contains("LIVE_HC_E2E_OK") && collected.contains("31 104") {
                        break;
                    }
                }
                _ => {}
            }
        }
        assert!(
            collected.contains("LIVE_HC_E2E_OK"),
            "expected LIVE_HC_E2E_OK in framed output, got: {collected:?}"
        );
        assert!(
            collected.contains("31 104"),
            "expected resized stty size '31 104', got: {collected:?}"
        );

        // Detach cleanly, then verify shell stays alive and screen/history survives reattach!
        attach.detach().await.unwrap();
        drop(attach);

        let read = backend
            .read_pane(&ReadPane {
                pane_id: pane_id.clone(),
                source: super::super::OutputSource::Recent,
                format: OutputFormat::Text,
                lines: 100,
                start: None,
                end: None,
            })
            .await
            .unwrap();
        assert!(
            read.text.contains("LIVE_HC_E2E_OK"),
            "expected LIVE_HC_E2E_OK in terminal.read after detach, got: {:?}",
            read.text
        );

        // Reattach synchronously via HcSyncClient (the exact Desktop codepath!)
        let sync_client = HcSyncClient::new(Some(sock.clone()));
        let live = sync_client.list_live_terminals().unwrap();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].address, pane_id.as_str());

        let mut sync_attach = sync_client
            .attach_framed(pane_id.as_str(), 104, 31, 200, None)
            .unwrap();
        let mut reattached_bytes = Vec::new();
        for (ch, kind, payload) in sync_attach.early_frames {
            if ch == sync_attach.channel && kind == wire::DATA {
                reattached_bytes.extend_from_slice(&payload);
            }
        }
        let _ = sync_attach
            .reader
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(2)));
        while !String::from_utf8_lossy(&reattached_bytes).contains("LIVE_HC_E2E_OK") {
            match wire::read_frame_sync(&mut sync_attach.reader) {
                Ok(Some((ch, wire::DATA, payload))) if ch == sync_attach.channel => {
                    reattached_bytes.extend_from_slice(&payload);
                }
                _ => break,
            }
        }
        let reattached_text = String::from_utf8_lossy(&reattached_bytes);
        assert!(
            reattached_text.contains("LIVE_HC_E2E_OK"),
            "expected LIVE_HC_E2E_OK on Desktop sync reattach, got: {reattached_text:?}"
        );
        let _ = wire::write_frame_sync(
            &mut sync_attach.writer,
            sync_attach.channel,
            wire::CLOSE,
            &[],
        );

        // Test terminal.keys and terminal.kill
        backend
            .send_keys(&pane_id, &["ctrl+c".into(), "enter".into()])
            .await
            .unwrap();
        backend.close_pane(&pane_id).await.unwrap();
        assert!(backend.list_live_terminals().await.unwrap().is_empty());

        // Stop isolated test server cleanly
        let _ = backend.call("server.stop", json!({})).await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
