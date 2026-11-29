//! Built-in herdr-core (`hc`) terminal backend. Terminals only: herdr-core's
//! agent features (templates, `terminal.send` delivery, status reports) are not
//! used, and the agent operations of [`TerminalBackend`] are unsupported here.
//!
//! Speaks herdr-core protocol generation 1 over its Unix socket:
//! newline-delimited JSON-RPC 2.0 for control calls and event subscriptions,
//! and the framed mode ([`wire`]) for an interactive attach.
//!
//! The gateway owns the server ([`server`]): the executable is the one compiled
//! into this binary, its socket lives in a private directory, and it runs as
//! `HC_SESSION=muqun` so a user's own `hc` sessions are never touched.
//!
//! A herdr-core terminal is mapped onto the neutral model through labels:
//! `muqun.workspace`/`muqun.workspace_label` group terminals into a workspace,
//! `muqun.tab`/`muqun.tab_label` into a tab, `muqun.label` names the pane, and
//! `muqun.owner`/`muqun.origin` record which device made a kept terminal
//! (`crate::terminal::kept`).

#[cfg(unix)]
mod attach;
#[cfg(unix)]
pub mod server;
#[cfg(unix)]
mod sync;
pub mod wire;

#[cfg(not(unix))]
pub mod server {
    //! herdr-core needs a Unix host; this build carries none.
    pub const VERSION: &str = env!("MUQUN_HERDR_CORE_VERSION");
    pub const EMBEDDED: bool = false;
    pub fn session_socket(_configured: &str) -> anyhow::Result<std::path::PathBuf> {
        anyhow::bail!("herdr-core needs a Unix host")
    }
}

#[cfg(unix)]
pub use attach::{AttachOptions, HcAttach};
#[cfg(unix)]
pub use sync::{ensure_server_running_sync, HcSyncAttach, HcSyncClient};

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
#[cfg(unix)]
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use super::keys::{unknown_key, KeyBase, KeyChord, KeyboardVocabulary, NamedKey};
use super::{
    Agent, AgentStatus, BackendActivity, BackendActivityStream, BackendError, BackendFuture,
    BackendKind, BackendMetadata, CreateTab, CreateWorkspace, OutputSource, Pane, PaneEnvVia,
    PaneId, PaneOutput, ReadPane, SendTextMode, SplitPane, StartAgent, StartedAgent, Tab, TabId,
    TerminalBackend, Workspace, WorkspaceId,
};

/// The protocol generation this client speaks. A server reporting another is
/// refused (`server::ensure_blocking`).
pub const PROTOCOL_GENERATION: u32 = 1;
pub const DEFAULT_WORKSPACE_ID: &str = "herdr-core";
pub const DEFAULT_WORKSPACE_LABEL: &str = "Herdr Core";

const LABEL_WORKSPACE: &str = "muqun.workspace";
const LABEL_WORKSPACE_TITLE: &str = "muqun.workspace_label";
const LABEL_TAB: &str = "muqun.tab";
const LABEL_TAB_TITLE: &str = "muqun.tab_label";
pub const LABEL_PANE_TITLE: &str = "muqun.label";
/// The device a kept terminal belongs to (`crate::terminal::kept`).
pub const LABEL_OWNER: &str = "muqun.owner";
/// How a kept terminal was made: `pty` (`/api/pty/ws`) or `api`
/// (`POST /api/pty/terminals`).
pub const LABEL_ORIGIN: &str = "muqun.origin";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// herdr-core sends `heartbeat` every 15 s on an event subscription.
const EVENT_SILENCE_LIMIT: Duration = Duration::from_secs(45);
const DEFAULT_COLS: u16 = 120;
const DEFAULT_ROWS: u16 = 36;

static NEXT_RPC_ID: AtomicU64 = AtomicU64::new(1);

fn next_id() -> u64 {
    NEXT_RPC_ID.fetch_add(1, Ordering::Relaxed)
}

// ---------------------------------------------------------------------------
// herdr-core's JSON-RPC types (the fields this backend reads)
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
pub struct HcForeground {
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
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
    pub state: String,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub created_ms: Option<u64>,
    #[serde(default = "default_cols")]
    pub cols: u16,
    #[serde(default = "default_rows")]
    pub rows: u16,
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

    fn label(&self, key: &str) -> Option<&str> {
        self.labels
            .get(key)
            .map(String::as_str)
            .filter(|v| !v.is_empty())
    }

    pub fn workspace_id(&self) -> String {
        self.label(LABEL_WORKSPACE)
            .unwrap_or(DEFAULT_WORKSPACE_ID)
            .to_owned()
    }

    pub fn workspace_label(&self) -> String {
        match self.label(LABEL_WORKSPACE_TITLE) {
            Some(label) => label.to_owned(),
            None if self.workspace_id() == DEFAULT_WORKSPACE_ID => {
                DEFAULT_WORKSPACE_LABEL.to_owned()
            }
            None => self.workspace_id(),
        }
    }

    pub fn tab_id(&self) -> String {
        self.label(LABEL_TAB).unwrap_or(&self.address).to_owned()
    }

    pub fn display_label(&self) -> Option<String> {
        self.label(LABEL_PANE_TITLE)
            .map(str::to_owned)
            .or_else(|| self.name.clone().filter(|v| !v.is_empty()))
            .or_else(|| (!self.title.is_empty()).then(|| self.title.clone()))
    }

    fn tab_label(&self) -> String {
        self.label(LABEL_TAB_TITLE)
            .map(str::to_owned)
            .or_else(|| self.display_label())
            .unwrap_or_else(|| self.address.clone())
    }

    pub fn owner(&self) -> Option<&str> {
        self.label(LABEL_OWNER)
    }

    pub fn origin(&self) -> Option<&str> {
        self.label(LABEL_ORIGIN)
    }
}

fn default_cols() -> u16 {
    DEFAULT_COLS
}

fn default_rows() -> u16 {
    DEFAULT_ROWS
}

/// The JSON reason herdr-core puts in an attach channel's `CLOSE` frame.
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
}

#[derive(Debug, Clone, Deserialize)]
pub struct HcCoreInfo {
    pub id: String,
}

#[derive(Debug, Clone, Deserialize)]
struct HcAttachResult {
    channel: u32,
    terminal: HcTerminal,
    #[serde(default)]
    automatic_input: bool,
}

/// What a new terminal starts with.
#[derive(Debug, Clone, Default)]
pub struct NewTerminal<'a> {
    pub cwd: Option<&'a Path>,
    pub cols: Option<u16>,
    pub rows: Option<u16>,
    pub env: Option<&'a serde_json::Map<String, Value>>,
    pub labels: BTreeMap<String, String>,
    pub display: Option<HcDisplay>,
}

/// herdr-core's error reply, by its stable `data.kind`. Its messages read
/// `no terminal "t9"` or `t1 has finished`; only the kind is relied on.
pub(crate) fn map_error(error: &Value) -> BackendError {
    let kind = error["data"]["kind"].as_str();
    match kind {
        Some("not_found" | "finished" | "machine_unknown") => BackendError::InvalidTarget("pane"),
        Some("unavailable") => BackendError::Unavailable,
        _ => BackendError::Refused {
            code: kind.map(str::to_owned),
            message: error["message"]
                .as_str()
                .unwrap_or("herdr-core request refused")
                .to_owned(),
        },
    }
}

/// Whether `id` is a local herdr-core address (`t7`, `t1b`). herdr-core also
/// resolves names and `machine/t7`; ids from clients are held to this form so
/// they can only ever name a terminal on this core.
pub fn is_terminal_address(id: &str) -> bool {
    id.len() <= 16
        && id.strip_prefix('t').is_some_and(|rest| {
            rest.starts_with(|c: char| c.is_ascii_digit())
                && rest
                    .bytes()
                    .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase())
        })
}

// ---------------------------------------------------------------------------
// Gateway TerminalBackend implementation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct HerdrCoreBackend {
    /// `None` when the configured socket could not be used (its directory
    /// failed the private-directory check); every call is then unavailable.
    socket: Option<PathBuf>,
}

impl HerdrCoreBackend {
    pub fn new(socket: Option<PathBuf>) -> Self {
        Self { socket }
    }

    /// The backend for a configured session's `socket_path`.
    pub fn for_session(socket_path: &str) -> Self {
        match server::session_socket(socket_path) {
            Ok(socket) => Self::new(Some(socket)),
            Err(error) => {
                tracing::error!("herdr-core: {error:#}");
                Self::new(None)
            }
        }
    }

    pub fn socket(&self) -> Option<&Path> {
        self.socket.as_deref()
    }

    pub async fn call(&self, method: &str, params: Value) -> Result<Value, BackendError> {
        let response = tokio::time::timeout(REQUEST_TIMEOUT, self.exchange(method, params))
            .await
            .map_err(|_| BackendError::Unavailable)??;
        if let Some(error) = response.get("error") {
            return Err(map_error(error));
        }
        Ok(response.get("result").cloned().unwrap_or(Value::Null))
    }

    #[cfg(unix)]
    async fn exchange(&self, method: &str, params: Value) -> Result<Value, BackendError> {
        let socket = self.socket.as_deref().ok_or(BackendError::Unavailable)?;
        let unavailable = |_| BackendError::Unavailable;
        let mut stream = tokio::net::UnixStream::connect(socket)
            .await
            .map_err(unavailable)?;
        let request = json!({
            "jsonrpc": "2.0",
            "id": next_id(),
            "method": method,
            "params": params,
        });
        let mut raw = request.to_string().into_bytes();
        raw.push(b'\n');
        stream.write_all(&raw).await.map_err(unavailable)?;
        let mut line = String::new();
        let n = BufReader::new(stream)
            .read_line(&mut line)
            .await
            .map_err(unavailable)?;
        if n == 0 {
            return Err(BackendError::Unavailable);
        }
        serde_json::from_str(line.trim()).map_err(|_| BackendError::InvalidResponse("reply"))
    }

    #[cfg(not(unix))]
    async fn exchange(&self, _method: &str, _params: Value) -> Result<Value, BackendError> {
        Err(BackendError::Unavailable)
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

    /// Live terminals, optionally only those carrying all of `labels`.
    pub async fn list_live_terminals(
        &self,
        labels: BTreeMap<String, String>,
    ) -> Result<Vec<HcTerminal>, BackendError> {
        let res = self
            .call("terminal.list", json!({ "all": false, "labels": labels }))
            .await?;
        let terms: Vec<HcTerminal> =
            serde_json::from_value(res.get("terminals").cloned().unwrap_or(json!([])))
                .map_err(|_| BackendError::InvalidResponse("terminal list"))?;
        Ok(terms.into_iter().filter(HcTerminal::is_live).collect())
    }

    async fn all_live(&self) -> Result<Vec<HcTerminal>, BackendError> {
        self.list_live_terminals(BTreeMap::new()).await
    }

    pub async fn get_terminal(&self, id: &str) -> Result<HcTerminal, BackendError> {
        let res = self.call("terminal.get", json!({ "terminal": id })).await?;
        serde_json::from_value(res).map_err(|_| BackendError::InvalidResponse("terminal"))
    }

    async fn live_terminal(&self, id: &str) -> Result<HcTerminal, BackendError> {
        let term = self.get_terminal(id).await?;
        if term.is_live() {
            Ok(term)
        } else {
            Err(BackendError::InvalidTarget("pane"))
        }
    }

    /// A new kept shell (`keep`: replaced by a shell if its program is lost),
    /// removed by herdr-core once it exits (`rm`), so finished terminals do not
    /// pile up.
    ///
    /// Without a size it starts at herdr-core's headless size (200x120 unless
    /// configured otherwise), which is also the size it returns to whenever its
    /// last viewer detaches; a size given here lasts only until then. So only
    /// a terminal a viewer is about to attach to is given one.
    pub async fn run_terminal(&self, new: NewTerminal<'_>) -> Result<HcTerminal, BackendError> {
        let mut params = json!({
            "keep": true,
            "rm": true,
            "labels": new.labels,
        });
        if let (Some(cols), Some(rows)) = (new.cols, new.rows) {
            params["size"] = json!({ "cols": cols.max(1), "rows": rows.max(1) });
        }
        if let Some(dir) = new.cwd {
            params["cwd"] = json!(dir.to_string_lossy());
        }
        if let Some(env) = new.env {
            let env: BTreeMap<&String, String> = env
                .iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| (k, v.as_str().map_or_else(|| v.to_string(), str::to_owned)))
                .collect();
            params["env"] = json!(env);
        }
        if let Some(display) = new.display {
            params["display"] = serde_json::to_value(display).unwrap_or(Value::Null);
        }
        let res = self.call("terminal.run", params).await?;
        serde_json::from_value(res.get("terminal").cloned().unwrap_or(res))
            .map_err(|_| BackendError::InvalidResponse("terminal.run"))
    }

    /// End a terminal's program and remove the finished terminal. A terminal
    /// already gone is not an error.
    pub async fn kill_and_remove(&self, id: &str) -> Result<(), BackendError> {
        match self.call("terminal.kill", json!({ "terminal": id })).await {
            Ok(_) | Err(BackendError::InvalidTarget(_)) => {}
            Err(error) => return Err(error),
        }
        match self.call("terminal.rm", json!({ "terminal": id })).await {
            Ok(_) | Err(BackendError::InvalidTarget(_)) => Ok(()),
            Err(error) => Err(error),
        }
    }

    async fn kill_all(&self, terminals: Vec<HcTerminal>) -> Result<(), BackendError> {
        let mut first_error = None;
        for term in terminals {
            if let Err(error) = self.kill_and_remove(&term.address).await {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// Type `bytes` into a live terminal without resizing it (review B1): a
    /// `resumed` attach at the terminal's current size takes no size until it
    /// types, and then takes the one the terminal already has.
    #[cfg(unix)]
    pub async fn send_input(&self, id: &str, bytes: &[u8]) -> Result<(), BackendError> {
        let socket = self.socket.as_deref().ok_or(BackendError::Unavailable)?;
        let term = self.live_terminal(id).await?;
        let mut attach = HcAttach::connect(
            socket,
            id,
            AttachOptions {
                cols: term.cols,
                rows: term.rows,
                resumed: true,
                ..AttachOptions::default()
            },
        )
        .await?;
        let unavailable = |_| BackendError::Unavailable;
        attach.send(wire::DATA, bytes).await.map_err(unavailable)?;
        attach.detach().await.map_err(unavailable)
    }

    #[cfg(not(unix))]
    pub async fn send_input(&self, _id: &str, _bytes: &[u8]) -> Result<(), BackendError> {
        Err(BackendError::Unavailable)
    }

    fn terminal_to_pane(
        &self,
        term: &HcTerminal,
        history_identity: Option<String>,
        focused: bool,
    ) -> Pane {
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
            agent: None,
            agent_status: AgentStatus::Unknown,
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

    async fn panes(&self, history_identity: Option<String>) -> Result<Vec<Pane>, BackendError> {
        // herdr-core has no focus; the first listed pane stands in for it.
        Ok(self
            .all_live()
            .await?
            .iter()
            .enumerate()
            .map(|(idx, t)| self.terminal_to_pane(t, history_identity.clone(), idx == 0))
            .collect())
    }
}

/// The app's key names in herdr-core's spelling (`enter`, `ctrl+c`, `a`).
fn translate_gateway_key(raw: &str) -> Result<String, BackendError> {
    let chord = KeyChord::parse(raw).ok_or_else(|| unknown_key(raw))?;
    let mut shift = chord.shift;
    let key = match chord.base {
        KeyBase::Named(named) => named.name().into_owned(),
        KeyBase::Char(c) => {
            if c.is_ascii_uppercase() {
                shift = true;
            }
            match c.to_ascii_lowercase() {
                c @ ('a'..='z'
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
                | '/') => c.to_string(),
                '\\' => "backslash".to_owned(),
                _ => return Err(unknown_key(raw)),
            }
        }
    };
    let mut parts: Vec<&str> = Vec::with_capacity(4);
    if chord.ctrl {
        parts.push("ctrl");
    }
    if chord.alt {
        parts.push("alt");
    }
    if shift {
        parts.push("shift");
    }
    parts.push(&key);
    Ok(parts.join("+"))
}

fn translate_event_to_activity(event_val: &Value) -> Option<BackendActivity> {
    let params = event_val.get("params")?;
    let kind = params.get("type").and_then(Value::as_str)?;
    let name = match kind {
        "created" | "finished" | "removed" | "lost" | "restarted" | "title" | "labels" | "size" => {
            "layout_updated"
        }
        _ => return None,
    };
    let terminal = params
        .get("terminal")
        .and_then(Value::as_str)
        .unwrap_or_default();
    Some(BackendActivity {
        name: name.to_owned(),
        payload: json!({
            "event": name,
            "data": {
                "backend": "herdr-core",
                "type": kind,
                "pane_id": terminal,
                "terminal": terminal,
                "detail": params.get("data").cloned().unwrap_or_else(|| json!({})),
            }
        }),
    })
}

const NO_AGENTS: &str = "terminal agents (herdr-core runs terminals only)";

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
        Box::pin(async move {
            #[cfg(not(unix))]
            {
                Err(BackendError::Unavailable)
            }
            #[cfg(unix)]
            {
                let socket = self.socket.as_deref().ok_or(BackendError::Unavailable)?;
                let unavailable = |_| BackendError::Unavailable;
                let mut stream = tokio::net::UnixStream::connect(socket)
                    .await
                    .map_err(unavailable)?;
                let req = json!({
                    "jsonrpc": "2.0",
                    "id": next_id(),
                    "method": "events.subscribe",
                    "params": {}
                });
                let mut raw = req.to_string().into_bytes();
                raw.push(b'\n');
                stream.write_all(&raw).await.map_err(unavailable)?;

                let mut reader = BufReader::new(stream);
                let mut first = String::new();
                let n = tokio::time::timeout(REQUEST_TIMEOUT, reader.read_line(&mut first))
                    .await
                    .map_err(|_| BackendError::Unavailable)?
                    .map_err(unavailable)?;
                if n == 0 {
                    return Err(BackendError::Unavailable);
                }
                let reply: Value = serde_json::from_str(first.trim())
                    .map_err(|_| BackendError::InvalidResponse("events.subscribe"))?;
                if let Some(error) = reply.get("error") {
                    return Err(map_error(error));
                }

                let activity = async_stream::stream! {
                    let mut line = String::new();
                    loop {
                        line.clear();
                        // herdr-core sends a heartbeat every 15 s; silence
                        // well past that is a dead connection.
                        let read = tokio::time::timeout(
                            EVENT_SILENCE_LIMIT,
                            reader.read_line(&mut line),
                        )
                        .await;
                        match read {
                            Ok(Ok(n)) if n > 0 => {
                                let Ok(val) = serde_json::from_str::<Value>(line.trim()) else {
                                    continue;
                                };
                                match val.get("method").and_then(Value::as_str) {
                                    Some("event") => {
                                        if let Some(ev) = translate_event_to_activity(&val) {
                                            yield Ok(ev);
                                        }
                                    }
                                    Some("missed") => yield Ok(BackendActivity {
                                        name: "layout_updated".to_owned(),
                                        payload: json!({
                                            "event": "layout_updated",
                                            "data": { "backend": "herdr-core", "type": "missed" }
                                        }),
                                    }),
                                    _ => {}
                                }
                            }
                            _ => {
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
            let terminals = self.all_live().await?;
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

            Ok(order
                .into_iter()
                .enumerate()
                .map(|(idx, ws_id)| {
                    let members = &grouped[&ws_id];
                    let tabs: HashSet<String> = members.iter().map(|t| t.tab_id()).collect();
                    Workspace {
                        label: members[0].workspace_label(),
                        number: Some((idx + 1) as u32),
                        focused: idx == 0,
                        active_tab_id: Some(TabId::new(members[0].tab_id())),
                        tab_count: Some(u32::try_from(tabs.len()).unwrap_or(u32::MAX)),
                        pane_count: Some(u32::try_from(members.len()).unwrap_or(u32::MAX)),
                        agent_status: AgentStatus::Unknown,
                        repo_root: None,
                        checkout_path: members[0].effective_cwd(),
                        id: WorkspaceId::new(ws_id),
                    }
                })
                .collect())
        })
    }

    fn list_tabs(&self) -> BackendFuture<'_, Vec<Tab>> {
        Box::pin(async move {
            let terminals = self.all_live().await?;
            let mut order: Vec<(String, String)> = Vec::new();
            let mut grouped: HashMap<(String, String), Vec<&HcTerminal>> = HashMap::new();
            for term in &terminals {
                let key = (term.workspace_id(), term.tab_id());
                if !grouped.contains_key(&key) {
                    order.push(key.clone());
                }
                grouped.entry(key).or_default().push(term);
            }
            Ok(order
                .into_iter()
                .enumerate()
                .map(|(idx, key)| {
                    let members = &grouped[&key];
                    Tab {
                        label: members[0].tab_label(),
                        focused: idx == 0,
                        active_pane_id: Some(PaneId::new(&members[0].address)),
                        pane_count: Some(u32::try_from(members.len()).unwrap_or(u32::MAX)),
                        workspace_id: WorkspaceId::new(key.0),
                        id: TabId::new(key.1),
                    }
                })
                .collect())
        })
    }

    fn list_panes(&self) -> BackendFuture<'_, Vec<Pane>> {
        Box::pin(async move {
            let history_identity = self.core_history_identity().await;
            self.panes(history_identity).await
        })
    }

    fn list_panes_for_liveness(&self) -> BackendFuture<'_, Vec<Pane>> {
        Box::pin(self.panes(None))
    }

    fn list_agents(&self) -> BackendFuture<'_, Vec<Agent>> {
        // No agent detection on this backend: an honest empty list, so the
        // snapshot and the agents plane carry on with the other backends.
        Box::pin(async { Ok(Vec::new()) })
    }

    fn runs_agents(&self) -> bool {
        false
    }

    fn get_pane<'a>(&'a self, id: &'a PaneId) -> BackendFuture<'a, Pane> {
        Box::pin(async move {
            let term = self.live_terminal(id.as_str()).await?;
            let history_identity = self.core_history_identity().await;
            Ok(self.terminal_to_pane(&term, history_identity, true))
        })
    }

    fn get_agent<'a>(&'a self, _target: &'a str) -> BackendFuture<'a, Agent> {
        Box::pin(async { Err(BackendError::InvalidTarget("agent")) })
    }

    fn read_pane<'a>(&'a self, request: &'a ReadPane) -> BackendFuture<'a, PaneOutput> {
        Box::pin(async move {
            // `terminal.read` is the screen plus `lines` of history, as plain
            // text: no ANSI and no absolute range, so `range` stays `None`
            // (see `PaneRange`) and a tail read is cut to the lines asked for.
            let tail = match request.source {
                OutputSource::Visible => None,
                OutputSource::Recent | OutputSource::RecentUnwrapped | OutputSource::Detection => {
                    Some(request.lines as usize)
                }
            };
            let res = self
                .call(
                    "terminal.read",
                    json!({
                        "terminal": request.pane_id.as_str(),
                        "lines": tail.unwrap_or(0),
                    }),
                )
                .await?;
            let text = res.get("text").and_then(Value::as_str).unwrap_or_default();
            let text = match tail {
                Some(lines) => {
                    let all: Vec<&str> = text.lines().collect();
                    all[all.len().saturating_sub(lines)..].join("\n")
                }
                None => text.to_owned(),
            };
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
            let term = self
                .run_terminal(NewTerminal {
                    cwd: request.cwd.as_deref(),
                    env: request.env.as_ref(),
                    labels: BTreeMap::from([
                        (LABEL_WORKSPACE.to_owned(), ws_id.clone()),
                        (LABEL_WORKSPACE_TITLE.to_owned(), label.clone()),
                    ]),
                    ..NewTerminal::default()
                })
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
            let matching: Vec<_> = self
                .all_live()
                .await?
                .into_iter()
                .filter(|t| t.workspace_id() == id.as_str())
                .collect();
            if matching.is_empty() {
                return Err(BackendError::InvalidTarget("workspace"));
            }
            for term in matching {
                self.call(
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
            let matching: Vec<_> = self
                .all_live()
                .await?
                .into_iter()
                .filter(|t| t.workspace_id() == id.as_str())
                .collect();
            if matching.is_empty() {
                return Err(BackendError::InvalidTarget("workspace"));
            }
            self.kill_all(matching).await
        })
    }

    fn create_tab<'a>(&'a self, request: &'a CreateTab) -> BackendFuture<'a, Tab> {
        Box::pin(async move {
            let ws_id = request
                .workspace_id
                .as_ref()
                .map(|w| w.as_str().to_owned())
                .unwrap_or_else(|| DEFAULT_WORKSPACE_ID.to_owned());
            let tab_id = format!("tab-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
            let mut labels = BTreeMap::from([
                (LABEL_WORKSPACE.to_owned(), ws_id.clone()),
                (LABEL_TAB.to_owned(), tab_id.clone()),
            ]);
            // The workspace's name lives on its members; a new member carries it.
            if let Some(ws_label) = self
                .all_live()
                .await?
                .iter()
                .find(|t| t.workspace_id() == ws_id)
                .and_then(|t| t.label(LABEL_WORKSPACE_TITLE).map(str::to_owned))
            {
                labels.insert(LABEL_WORKSPACE_TITLE.to_owned(), ws_label);
            }
            if let Some(label) = request.label.as_deref().filter(|s| !s.is_empty()) {
                labels.insert(LABEL_TAB_TITLE.to_owned(), label.to_owned());
            }
            let term = self
                .run_terminal(NewTerminal {
                    cwd: request.cwd.as_deref(),
                    env: request.env.as_ref(),
                    labels,
                    ..NewTerminal::default()
                })
                .await?;
            Ok(Tab {
                id: TabId::new(tab_id),
                workspace_id: WorkspaceId::new(ws_id),
                label: term.tab_label(),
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
            let matching: Vec<_> = self
                .all_live()
                .await?
                .into_iter()
                .filter(|t| t.tab_id() == id.as_str())
                .collect();
            if matching.is_empty() {
                return Err(BackendError::InvalidTarget("tab"));
            }
            // The tab's own label, on each member; pane labels are untouched.
            for term in matching {
                self.call(
                    "terminal.label",
                    json!({
                        "terminal": term.address,
                        "labels": { LABEL_TAB_TITLE: label }
                    }),
                )
                .await?;
            }
            Ok(())
        })
    }

    fn close_tab<'a>(&'a self, id: &'a TabId) -> BackendFuture<'a, ()> {
        Box::pin(async move {
            let matching: Vec<_> = self
                .all_live()
                .await?
                .into_iter()
                .filter(|t| t.tab_id() == id.as_str())
                .collect();
            if matching.is_empty() {
                return Err(BackendError::InvalidTarget("tab"));
            }
            self.kill_all(matching).await
        })
    }

    fn focus_pane<'a>(&'a self, id: &'a PaneId) -> BackendFuture<'a, ()> {
        Box::pin(async move {
            self.live_terminal(id.as_str()).await?;
            Ok(())
        })
    }

    fn rename_pane<'a>(&'a self, id: &'a PaneId, label: &'a str) -> BackendFuture<'a, ()> {
        Box::pin(async move {
            self.call(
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
            self.live_terminal(id.as_str()).await?;
            self.kill_and_remove(id.as_str()).await
        })
    }

    fn split_pane<'a>(&'a self, request: &'a SplitPane) -> BackendFuture<'a, Pane> {
        Box::pin(async move {
            let existing = self.live_terminal(request.pane_id.as_str()).await?;
            let mut labels = BTreeMap::from([
                (LABEL_WORKSPACE.to_owned(), existing.workspace_id()),
                (LABEL_TAB.to_owned(), existing.tab_id()),
            ]);
            for key in [LABEL_WORKSPACE_TITLE, LABEL_TAB_TITLE] {
                if let Some(value) = existing.label(key) {
                    labels.insert(key.to_owned(), value.to_owned());
                }
            }
            let cwd = request.cwd.clone().or_else(|| existing.effective_cwd());
            let term = self
                .run_terminal(NewTerminal {
                    cwd: cwd.as_deref(),
                    env: request.env.as_ref(),
                    labels,
                    ..NewTerminal::default()
                })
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
            let payload = match mode {
                SendTextMode::Paste if text.contains(['\n', '\r']) => {
                    [b"\x1b[200~", text.as_bytes(), b"\x1b[201~"].concat()
                }
                SendTextMode::Paste | SendTextMode::Keys => text.as_bytes().to_vec(),
            };
            self.send_input(id.as_str(), &payload).await
        })
    }

    fn send_keys<'a>(&'a self, id: &'a PaneId, keys: &'a [String]) -> BackendFuture<'a, ()> {
        Box::pin(async move {
            if keys.is_empty() {
                return Ok(());
            }
            let translated = keys
                .iter()
                .map(|raw| translate_gateway_key(raw))
                .collect::<Result<Vec<_>, _>>()?;
            match self
                .call(
                    "terminal.keys",
                    json!({ "terminal": id.as_str(), "keys": translated }),
                )
                .await
            {
                Ok(_) => Ok(()),
                // herdr-core names the key it cannot press.
                Err(BackendError::Refused { code, message })
                    if code.as_deref() == Some("invalid_params") =>
                {
                    Err(BackendError::KeyUnsupported(message))
                }
                Err(error) => Err(error),
            }
        })
    }

    fn keyboard<'a>(
        &'a self,
        _metadata: &'a BackendMetadata,
    ) -> BackendFuture<'a, Option<KeyboardVocabulary>> {
        // herdr-core refuses chords such as ctrl+shift+a: not extended.
        Box::pin(async move { Ok(Some(KeyboardVocabulary::new(&NamedKey::ALL, false))) })
    }

    fn focus_agent<'a>(&'a self, _target: &'a str) -> BackendFuture<'a, ()> {
        Box::pin(async { Err(BackendError::Unsupported(NO_AGENTS)) })
    }

    fn prompt_agent<'a>(&'a self, _target: &'a str, _text: &'a str) -> BackendFuture<'a, ()> {
        Box::pin(async { Err(BackendError::Unsupported(NO_AGENTS)) })
    }

    fn start_agent<'a>(&'a self, _request: &'a StartAgent) -> BackendFuture<'a, StartedAgent> {
        Box::pin(async { Err(BackendError::Unsupported(NO_AGENTS)) })
    }

    fn applies_pane_env(&self, _via: PaneEnvVia) -> BackendFuture<'_, bool> {
        // `terminal.run` takes an `env` map.
        Box::pin(async { Ok(true) })
    }

    fn probe_reachable(&self) -> BackendFuture<'_, bool> {
        Box::pin(async move { Ok(self.hello().await.is_ok()) })
    }
}

#[cfg(all(test, unix, herdr_core_embedded))]
pub(crate) mod test_core;
#[cfg(test)]
mod tests;
