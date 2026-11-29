#![recursion_limit = "256"]

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use anyhow::Context as _;
use axum::http::StatusCode;
use axum::Json;
use clap::Parser;
use serde_json::Value;

pub mod agents;
pub(crate) mod cli;
pub mod connectivity;
pub(crate) mod fleet;
pub(crate) mod mcp;
pub mod orchestration;
pub mod platform;
pub(crate) mod search;
pub(crate) mod tasks;
pub(crate) mod terminal;

// Backward-compatible re-exports at crate root
pub(crate) use agents::{agent_events, approvals};
pub(crate) use cli::*;
pub(crate) use connectivity::push::*;
pub(crate) use connectivity::{authority, gateway_listener, transport};
pub(crate) use platform::assets::*;
pub(crate) use platform::config::*;
pub use platform::gateway_control;
pub(crate) use platform::http::*;
pub(crate) use platform::manage::*;
pub(crate) use platform::metadata::*;
pub use platform::runtimes;
pub(crate) use platform::server::*;
pub use platform::set_directories;
pub use platform::update::Version as ReleaseVersion;
// Small pure helpers an embedding host shows the same way the gateway does:
// a "3m ago", a folder named from `~`, and whether a title is only an
// adapter's placeholder for an unnamed session.
pub use platform::manage::{
    local_gateway_client_file, local_pairing_invitation, relative_since, PairingCode,
    PairingInvitation,
};
/// Workspace `@` file search: the same bounded walk the terminal pane uses.
/// Desktop falls back here when the agent has no `find_files` (ACP/Cursor).
pub mod filesearch {
    pub use crate::terminal::composer::{
        kind_for_name, search_files, FileHit, FILE_SEARCH_DEFAULT_LIMIT, FILE_SEARCH_MAX_LIMIT,
    };
}
pub(crate) use platform::setup::*;
pub(crate) use platform::store::*;
pub(crate) use platform::uploads::*;
pub(crate) use platform::{discovery, git, i18n, parts, state_lock};
pub use tasks::service::{home_relative, untitled_placeholder};
pub use terminal::backend::herdr_core;
/// Where Muqun Desktop's retired terminal daemon kept its socket
/// (`MUQUN_TERM_SOCKET_PATH`, else `<config_dir>/muqun-desktop/term.sock`).
/// The gateway no longer connects to it; kept for Desktop, which still
/// names it while it moves to the gateway's own terminals.
pub fn desktop_terminal_socket() -> std::path::PathBuf {
    if let Ok(path) = std::env::var("MUQUN_TERM_SOCKET_PATH") {
        let trimmed = path.trim();
        if !trimmed.is_empty() {
            return std::path::PathBuf::from(trimmed);
        }
    }
    dirs::config_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("muqun-desktop")
        .join("term.sock")
}
pub(crate) use terminal::factory::*;
pub(crate) use terminal::routes::*;
pub(crate) use terminal::{
    backend, command_catalog, composer, login_env, native, scrollback, shortcuts, supervision,
};

use authority::{hash_token, identify_device, DeviceKind, DeviceRecord, PendingPairing};
use backend::{
    CreateTab as BackendCreateTab, CreateWorkspace as BackendCreateWorkspace,
    OutputFormat as BackendOutputFormat, OutputSource as BackendOutputSource,
    PaneId as BackendPaneId, ReadPane as BackendReadPane, SendTextMode as BackendSendTextMode,
    SplitDirection as BackendSplitDirection, SplitPane as BackendSplitPane, TabId as BackendTabId,
    WorkspaceId as BackendWorkspaceId,
};

#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) config: Config,
    /// Updated live when `PATCH /api/meta` renames this gateway before a restart.
    pub(crate) live_label: Arc<std::sync::RwLock<String>>,
    /// Guard preventing concurrent detached `POST /api/system/{update,restart}` spawns.
    pub(crate) system_op_in_flight: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) pending_pairing: Arc<Mutex<Option<PendingPairing>>>,
    pub(crate) pairing_requests: Arc<Mutex<VecDeque<u128>>>,
    pub(crate) push_tokens: Arc<Mutex<Vec<PushTokenRecord>>>,
    pub(crate) devices: Arc<Mutex<Vec<DeviceRecord>>>,
    pub(crate) assets: Arc<Mutex<AssetIndex>>,
    /// What panes with no scrollback of their own showed while the gateway was
    /// watching. Memory only, and only for those panes; see `scrollback`.
    pub(crate) scrollback: Arc<Mutex<scrollback::ScrollbackStore>>,
    /// Selected captured-history storage adapter. Current composition is memory
    /// only; future persistence belongs here, not in HTTP or live frame folding.
    pub(crate) history: Arc<dyn terminal::history::HistoryRepository>,
    /// The agent status transitions this gateway saw, so a phone coming back
    /// after a while can be told what happened. Memory only; see
    /// `agent_events`.
    pub(crate) agent_events: Arc<Mutex<agent_events::AgentEventLog>>,
    pub(crate) approval_events: tokio::sync::broadcast::Sender<ApprovalEvent>,
    /// One activity stream per session, shared by everyone who wants it. See
    /// [`subscribe_activity`].
    pub(crate) activity:
        Arc<Mutex<HashMap<String, tokio::sync::broadcast::Sender<SessionActivity>>>>,
    /// The last backend liveness ordering, reused briefly so a burst of
    /// clients asking at once is answered once. See [`SESSION_LIVENESS_TTL`].
    pub(crate) session_liveness: Arc<Mutex<SessionLivenessCache>>,
    /// The OpenCode agent, which comes and goes: it is discovered, adopted or
    /// started, and re-attached whenever it moves. Routes ask it for the
    /// current manager rather than holding one.
    pub(crate) agent_runtime: Arc<agents::AgentRuntime>,
    /// The open `GET /api/ws` event sockets, for the per-device and total
    /// caps. See `agents::ws_routes`.
    pub(crate) ws_connections: Arc<agents::ws_routes::WsRegistry>,
    /// The open `GET /api/pty/ws` interactive PTY sockets, for per-device and
    /// total caps. See `terminal::pty_ws`.
    pub(crate) pty_connections: Arc<terminal::pty_ws::PtyRegistry>,
    /// This process's instance generation: an opaque id minted once at start
    /// and never changed while the process lives. Everything the gateway
    /// keeps in memory -- the scrollback above all -- is only valid within
    /// one generation, so a client that sees it change drops what it holds
    /// and reads again. See [`new_generation`].
    pub(crate) generation: Arc<str>,
    /// The images agent text embeds by host path that this gateway has
    /// resolved for a client, so the asset content route can serve them. See
    /// `agents::message_images`.
    pub(crate) message_images: Arc<agents::message_images::MessageImages>,
    pub(crate) preview_cache: Arc<agents::preview_cache::PreviewCache>,
    /// The shared SQLite store, including durable transport replay identities.
    pub(crate) db: Arc<platform::store::sqlite::SqliteStore>,
    /// The assistant tokens `/mcp` accepts, kept in `db`. See `mcp::tokens`.
    pub(crate) mcp_tokens: Arc<dyn mcp::tokens::AssistantTokenStore>,
    /// Unified upstream MCP Hub (Tool Search + scoped proxy + upstream management).
    pub(crate) mcp_hub: Arc<mcp::hub::McpHub>,
    /// This machine's manifest and its cached toolchain probes. See `fleet`.
    pub(crate) fleet: Arc<fleet::FleetService>,
    /// The owner's other gateways and the accept switch. See `fleet::peers`.
    pub(crate) peers: Arc<fleet::peers::PeerService>,
    /// Tasks: delegated agent work and `exec.run` commands. See `tasks::service`.
    pub(crate) tasks: Arc<tasks::service::TaskService>,
    /// Every task change the service records, for the event socket.
    pub(crate) task_events: tokio::sync::broadcast::Sender<tasks::events::TaskDomainEvent>,
    pub(crate) home_overview: Arc<fleet::home_overview::OverviewCache>,
    /// Full-text search over agent session content. See `search`.
    pub(crate) search: Arc<search::SearchService>,
    #[cfg(test)]
    pub(crate) system_ops: Option<Arc<dyn platform::system_routes::SystemOps>>,
}

impl AppState {
    pub(crate) fn current_label(&self) -> String {
        self.live_label
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

/// A fresh instance generation. Opaque to clients: they compare it for
/// equality and nothing else.
pub(crate) fn new_generation() -> Arc<str> {
    uuid::Uuid::new_v4().to_string().into()
}

/// glibc keeps a heap arena per thread and retains freed pages: on a many-core
/// machine, 24+ Tokio workers parsing large JSON/transcript bursts hold 400+ MB
/// across 64 MB arenas. Two arenas, prompt trimming, and mmap for large blocks
/// return freed memory to the OS immediately (matching `muqun-desktop`).
#[cfg(target_env = "gnu")]
fn tune_allocator() {
    // SAFETY: plain glibc mallopt tuning calls, invoked single-threaded before
    // any runtime or worker thread exists.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
        libc::mallopt(libc::M_TRIM_THRESHOLD, 128 * 1024);
        libc::mallopt(libc::M_MMAP_THRESHOLD, 256 * 1024);
    }
}

#[cfg(not(target_env = "gnu"))]
fn tune_allocator() {}

/// The headless binary's entry point: parse the command line and dispatch it.
pub fn run_main() -> anyhow::Result<()> {
    tune_allocator();
    let cli = Cli::parse();
    // Before any subcommand, because every one of them either spawns a backend
    // program or writes down how to. An init system starts this process with an
    // environment that is not the user's -- and so does `ssh host muqun-gateway
    // setup`, and a `cron` line. See `login_env`.
    //
    // Before the runtime, deliberately. `adopt` writes to the process
    // environment, and setting an environment variable while another thread
    // may be reading one is the data race that made `set_var` unsafe in
    // edition 2024. Here nothing else exists yet: no worker threads, no tasks,
    // just this one thread and its arguments.
    //
    // On stderr rather than stdout: for `run` this is the gateway log, which is
    // where it is wanted, and for a command a human is watching it says nothing
    // at all, because a shell has already given the process everything.
    //
    // Only `run` (the log) and `status` say so: on every other command the
    // note is noise in front of the output a person asked for.
    let notes = login_env::adopt();
    if matches!(cli.command, Command::Run { .. } | Command::Status) {
        for note in notes {
            eprintln!("environment repaired from the login shell -- {note}");
        }
    }
    init_tracing();
    // Gateway is I/O-bound; capping Tokio workers keeps thread stacks,
    // allocator caches, and glibc arenas compact on high-core-count machines.
    let workers = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 4))
        .unwrap_or(4);
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .build()
        .context("failed to start the async runtime")?
        .block_on(dispatch(cli))
}

#[cfg(test)]
mod test_support;
#[cfg(test)]
pub(crate) use test_support::*;

pub(crate) type ApiResult<T> = Result<T, (StatusCode, Json<Value>)>;
