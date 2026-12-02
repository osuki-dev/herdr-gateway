//! Gateway and session metadata: capabilities, health facts, and liveness.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::discovery;
use crate::backend::{BackendFuture, Pane, TerminalBackend};
use crate::{
    backend_endpoint, terminal_backend, ApiResult, AppState, Config, SessionConfig,
    HERDR_PROTOCOL_MIN,
};

/// `metadata()` answers per session, reused for [`SESSION_LIVENESS_TTL`].
///
/// `/health` and `/api/meta` both describe every configured backend, and both
/// asked each one live on every request -- an RPC per backend per call, for an
/// answer that changes when a backend restarts and not otherwise. Every phone
/// polls on its own schedule, so the cost multiplied by devices.
///
/// Held behind the same one-second window liveness already uses, for the same
/// reason: short enough that a backend coming or going shows up inside a
/// second, long enough that a burst of clients asking at once is answered
/// once.
/// One session's answer and when it was taken.
type CachedMetadata = (std::time::Instant, (Value, Value));

pub(crate) const GATEWAY_API_VERSION: &str = "1.9.0";
pub(crate) const GATEWAY_API_MAJOR: u64 = 1;
pub(crate) const REMOTE_NAMED_COMMANDS_CAPABILITY: &str = "remote_named_commands_v1";

/// What this gateway *build* can do, independent of which terminal it is
/// attached to. Every entry here is announced unconditionally: the endpoint
/// exists, the code path is compiled in, and no backend can take it away.
///
/// A feature whose availability depends on the terminal on the other side does
/// not belong in this list -- see [`HERDR_CORE_CAPABILITIES`].
pub(crate) const API_CAPABILITIES: &[&str] = &[
    crate::orchestration::CAPABILITY,
    crate::orchestration::POOL_CAPABILITY,
    crate::orchestration::ROUTER_CAPABILITY,
    crate::orchestration::MODEL_LED_CAPABILITY,
    crate::orchestration::AUDIT_CAPABILITY,
    crate::orchestration::SHEPHERD_V2_CAPABILITY,
    "task_send_v1",
    "agent_catalog",
    // `visibility`/`picker` on discovery agents and
    // `PUT /api/agents/{kind}/visibility`.
    "agent_visibility",
    // A remembered ACP sign-in failure: discovery `signInFailedAtMs` and
    // `POST /api/agents/{kind}/signin-check`.
    "agent_signin_state",
    // `GET /api/agents/config`, `PATCH /api/agents/{kind}/config`
    // (CONTEXT.md, "Agent configuration").
    "agent_config_v1",
    // `GET /api/agent-catalog?agent_id=&directory=` fills `defaults` (model,
    // mode, effort) from the choice last made in that folder, then on this
    // computer; ACP agents list their last session's models before one opens.
    "agent_session_defaults",
    "agent_account_limits_v1",
    "multi_agent",
    "agent_forms",
    "agent_attention_v1",
    "agent_compaction_references_v1",
    "agent_lifecycle_notifications",
    // Pushes about a native agent session carry `asid` and `agent_id` (never
    // the asid in `session_id`): `agent.completed` when its turn ends (after
    // 30 s of idle, at most one per 2 min per session; not for a child session
    // or a sub-task), plus `approval` and `question`.
    "native_agent_push",
    "agent_mcp",
    crate::mcp::files::CAPABILITY,
    crate::mcp::hub::CAPABILITY,
    crate::mcp::transfer::TRANSFER_CAPABILITY,
    crate::mcp::transfer::GIT_SYNC_CAPABILITY,
    REMOTE_NAMED_COMMANDS_CAPABILITY,
    "agent_models",
    "agent_permissions",
    "agent_sessions",
    // Single-provider session pages; support is separately declared per agent.
    "agent_session_pages_v1",
    "agent_session_fork_v1",
    "agent_session_catalog_v1",
    "agent_message_generation_v1",
    "agent_session_runtime_v1",
    "codex_shared_daemon_v1",
    "agent_session_refresh_v1",
    "agent_session_resume_v1",
    "agent_session_delete_scoped",
    "capabilities_discovery",
    // `GET /api/search`: full-text search over agent session content.
    crate::search::CAPABILITY,
    crate::fleet::home::CAPABILITY,
    crate::fleet::home::COLLECTOR_CAPABILITY,
    crate::fleet::home_overview::CAPABILITY,
    "home_overview_resync_v1",
    "home_overview_sections_v1",
    "agent_history_ws_v1",
    "agent_history_window_v1",
    "agent_history_window_options_v1",
    "agent_computer_context_v1",
    "agent_discovery",
    "agent_timeline",
    // Older timeline pages; adapter support is separately declared per agent.
    "agent_timeline_earlier_v1",
    "agent_vcs",
    // `vcs/files`, `vcs/file` and `vcs/discard` on an agent session: git in
    // the session's directory, for every agent.
    "agent_vcs_files",
    // Developer Git Workbench operations (`vcs/overview`, `stage`, `unstage`,
    // `checkout`, `commit`, `sync`, `commits`) on an agent session.
    "vcs_git_ops_v1",
    // Paginated pull requests (`vcs/prs`) and PR checkout on an agent session.
    "vcs_prs_v1",
    "assets",
    "agent_audio_assets",
    "agent_file_assets",
    "agent_file_source_selection_v1",
    "agent_directory_search_v1",
    "agent_image_previews_v1",
    "agent_image_versions_v1",
    "asset_download",
    "device_revocation",
    "file_uploads",
    "session_asset_pages",
    "bounded_file_ranges",
    "git_diff",
    "git_worktrees",
    "pane_lazygit",
    "pane_lazygit_worktree",
    "one_time_pairing_codes",
    "pane_context",
    "pane_approvals",
    "pane_composer",
    "pane_file_search",
    "pane_interrupt",
    "pane_output_ansi",
    "pane_captured_history",
    // Segment-aware captured pagination in both memory and SQLite storage modes.
    "pane_captured_history_segments_v1",
    "pane_parts",
    "pane_parts_native",
    "pane_shortcuts",
    // The same three Changes routes on a terminal pane, in its cwd.
    "pane_vcs_files",
    "per_device_tokens",
    "push_notifications",
    "push_token_revocation",
    // Push delivery requires an authenticated registration owned by a paired app.
    "push_token_owner_binding_v1",
    "recent_cwds",
    // `GET /api/sessions/{id}/snapshot`, whose `agents` array is the same one
    // `GET .../agents` answers with -- `instance_id` and `target` included --
    // so a client can prewarm a whole session in one call. Announced so the
    // app can ask rather than probe for a 404 and guess at the shape.
    "session_snapshot",
    "terminal_backends",
    "terminal_session_liveness",
    "terminal_input",
    // `planes.terminal.backends[].keyboard` in `/api/discovery`: the key
    // names and chords `send-keys` delivers per backend, and `400
    // key_unsupported` for the rest. Lets the app feature-detect without
    // parsing the planes.
    "terminal_keyboard",
    // `GET /api/ws`: one WebSocket per device carrying the agent events of
    // any number of sessions. Also announced as `transports.websocket` in
    // `/api/discovery`. The per-session SSE stream stays the fallback.
    "ws_events",
    // `GET /api/fleet/self`: this machine's capability manifest.
    "fleet",
    // `/api/tasks*` (the task ledger: delegations and command runs) and the
    // `task.updated` frame on `/api/ws`. Not `tasks`, which is the older
    // `POST /api/sessions/{id}/tasks` dispatch.
    "task_ledger",
    // `POST /api/tasks` (a device opens a delegation) and, in the same build,
    // the task tree: `parent_task_id`, `origin`, `label`, `requested_by` and
    // `children` on every task view and `GET /api/tasks?root=<id>`.
    "task_ledger_create",
    // `POST /api/tasks` takes `delivery: "session"`, refused with `400
    // invalid_request` when that agent has no session adapter attached
    // (`"pane"` is `501 feature_unsupported`: agents are no longer started in
    // terminal panes); each discovery entry says what it can as
    // `ledgerDelivery`.
    "task_ledger_delivery",
    // A delegation is `done` only on an explicit
    // signal: the agent's `tasks.complete` MCP call, its MUQUN_TASK_DONE
    // marker line, or the device's `POST /api/tasks/{id}/complete` (for an
    // `idle_unconfirmed` or `waiting` task it opened). A session agent whose
    // turn ends without one is `idle_unconfirmed`.
    "task_ledger_complete",
    // `DELETE /api/tasks/{id}` (an app device): an ended task -- done,
    // failed, cancelled or idle_unconfirmed -- goes with its history, and
    // `task.deleted` (`{"task_id"}`) is published; a running one is
    // `409 task_active`.
    "task_ledger_delete",
    // `subscribe_tasks` on `/api/ws`: task views without session events.
    "task_ws_subscription",
    // The task view of P1's Home card: `tasks.complete` takes `outcome`
    // (`blocked` moves a delegation to `waiting`, as the MUQUN_TASK_BLOCKED
    // marker does); a `waiting` task's `summary` is what the user is asked;
    // `title` is always set (label, the session's own name, or the goal's
    // first sentence); `progress` names a tool call in words.
    "task_outcome",
    // Where a task the device opens without `cwd` runs: `GET
    // /api/tasks/defaults` and the `defaults` frame on `subscribe_tasks`
    // (`default_cwd`, named from `~`).
    "task_defaults",
    // Other computers of the owner: `GET/POST /api/peers`,
    // `PATCH/DELETE /api/peers/{id}`, `POST /api/pair/pending` (a code minted for
    // another gateway), `PUT /api/fleet/settings` (`accept_delegations`),
    // `kind: "gateway"` devices, `tasks.delegate` with `machine`, mirror
    // tasks (`binding.kind == "peer"`, `peer_reachable`, `peer_last_seen_ms`)
    // and tasks another computer opened (`origin: "peer"`,
    // `requested_by.kind == "gateway"`).
    "fleet_peers",
    // `GET /api/pty/ws`: interactive remote PTY WebSocket for paired
    // Desktop/App devices (Unix hosts only).
    #[cfg(unix)]
    "remote_pty_v1",
    // `GET/POST /api/system/update`, `POST /api/system/restart`, and
    // `GET /api/fleet/settings`: remote Gateway update, restart, and fleet
    // settings readback.
    "remote_gateway_update_v1",
];

/// `/mcp` on this listener: the gateway as an MCP server for agents on this
/// machine (loopback, assistant token). Also `transports.mcp` in discovery.
/// Conditional on `mcp.enabled`, because switching it off removes the route.
pub(crate) const MCP_SERVER_CAPABILITY: &str = "mcp_server";
/// `GET`/`POST /api/system/terminal-access`: macOS folder access of terminals.
pub(crate) const TERMINAL_ACCESS_CAPABILITY: &str = "terminal_access_v1";

/// Captured-history checkpoints are kept on disk and recovered after a
/// restart. Conditional on `history.storage: sqlite`, because with `memory`
/// there is nothing to recover and an App must not offer it, and on a platform
/// that can verify process identity, without which nothing is ever recovered.
pub(crate) const HISTORY_CHECKPOINT_CAPABILITY: &str = "pane_captured_history_sqlite_checkpoint";
/// Kept herdr-core terminals (CONTEXT.md, "Kept terminals"): the
/// gateway-owned herdr-core backend, `/api/pty/ws` with `persistent` /
/// `terminal_id` / `history` / `close.kill`, and `GET`/`POST
/// /api/pty/terminals`. Advertised only while they work: this build carries
/// herdr-core, the configuration has a herdr-core session, and its server is
/// up.
/// `pty_terminals_v2` adds creator-set `origin` (also `?origin=` on the
/// listing and on the WebSocket `open`), and `DELETE`, `.../input` and
/// `.../output` on one kept terminal.
pub(crate) const HERDR_CORE_CAPABILITIES: [&str; 4] = [
    "herdr_core_backend_v1",
    "persistent_pty_v1",
    "pty_terminals_v1",
    "pty_terminals_v2",
];

/// `kept_terminals` in `/api/meta` (CONTEXT.md, "Kept terminals").
fn kept_terminals(config: &crate::Config) -> Value {
    #[cfg(unix)]
    {
        crate::terminal::kept::status(config)
    }
    #[cfg(not(unix))]
    {
        let _ = config;
        json!({"supported": false, "available": false, "reason": "not_configured"})
    }
}

/// Whether [`HERDR_CORE_CAPABILITIES`] hold right now.
pub(crate) fn herdr_core_ready(config: &crate::Config) -> bool {
    #[cfg(unix)]
    {
        crate::terminal::kept::ready(config)
    }
    #[cfg(not(unix))]
    {
        let _ = config;
        false
    }
}

/// The gateway-wide list: the build's own capabilities, plus `mcp_server`
/// while `mcp.enabled` is true, plus the history checkpoint capability while
/// `history.storage` is `sqlite`, plus the herdr-core capabilities while kept
/// terminals work.
///
/// Nothing else in the list is conditional, and nothing else should become
/// conditional without the same justification (both config-gated entries have
/// it: the config switch removes the behaviour): a capability that comes and goes
/// with a socket is a capability a client has to re-check, and every entry in
/// [`API_CAPABILITIES`] is true for as long as this binary is running.
pub(crate) fn gateway_capabilities(
    mcp_enabled: bool,
    history_checkpoints: bool,
    herdr_core_ready: bool,
) -> Vec<&'static str> {
    let mut capabilities: Vec<&'static str> = API_CAPABILITIES.to_vec();
    if herdr_core_ready {
        capabilities.extend(HERDR_CORE_CAPABILITIES);
    }
    if mcp_enabled {
        capabilities.push(MCP_SERVER_CAPABILITY);
    }
    if cfg!(target_os = "macos") && herdr_core_ready {
        capabilities.push(TERMINAL_ACCESS_CAPABILITY);
    }
    if history_checkpoints && crate::terminal::backend::PROCESS_IDENTITY_SUPPORTED {
        capabilities.push(HISTORY_CHECKPOINT_CAPABILITY);
    }
    capabilities
}

/// Whether this device's requests are sealed by the application-layer
/// transport.
///
/// It is a property of the device, not of the gateway: a device paired while
/// `transport_encryption` was `disabled` holds no transport key and is
/// authorised on its bearer token alone. In `disabled` mode it stays that
/// way after a sealed device is paired beside it; in `required` mode
/// `require_device` refuses it with `426 device_repair_required` until it
/// pairs again, and demands the proof header from every device it serves.
/// So the honest answer to "is this connection encrypted at the application
/// layer" is about the device asking.
pub(crate) fn device_seals_its_transport(state: &AppState, device_id: &str) -> bool {
    state.devices.lock().is_ok_and(|devices| {
        devices
            .iter()
            .any(|device| device.id == device_id && device.transport_key.is_some())
    })
}

pub(crate) async fn gateway_metadata(
    state: &AppState,
    application_layer_encryption: bool,
) -> ApiResult<Value> {
    // The primary session described below must be the one `GET /api/sessions`
    // leads with, not merely the first configured one: with tmux dead or
    // empty and herdr live, the app connects to whichever session
    // `sessions[0]` names, and `assertSupportedHerdr` has to validate *that*
    // session's metadata, not a stored-order tmux entry that always reports
    // `compatible: true`. See `ordered_sessions`.
    let ordered = ordered_sessions(state).await;
    let primary = ordered.first().copied();
    let mut backends = Vec::with_capacity(state.config.sessions.len());
    let mut primary_metadata = None;
    let mut legacy_herdr = None;
    for session in &state.config.sessions {
        let (metadata, compatibility) = session_metadata(session).await;
        let metadata = json!({
            "sessionId": session.id,
            "label": session.label,
            "kind": session.backend,
            "connected": metadata.get("connected").cloned().unwrap_or(json!(false)),
            "version": metadata.get("version").cloned().unwrap_or(Value::Null),
            "protocol": metadata.get("protocol").cloned().unwrap_or(Value::Null),
            // Always present and empty: no session offers more than the
            // build (Herdr collaboration was the one thing that did). An app
            // that finds the key stops guessing from the backend's version.
            "capabilities": [],
        });
        if let Some(primary_session) = primary {
            if session.id == primary_session.id {
                primary_metadata = Some(metadata.clone());
                legacy_herdr = Some(compatibility);
            }
        }
        backends.push(metadata);
    }
    let planes = discovery::build_health_planes(state).await;
    Ok(json!({
        "ok": true,
        "gatewayVersion": env!("CARGO_PKG_VERSION"),
        "apiVersion": GATEWAY_API_VERSION,
        "transport_versions": crate::connectivity::transport::SUPPORTED_VERSIONS,
        "apiMajor": GATEWAY_API_MAJOR,
        "generation": &*state.generation,
        "minimumCompatibleApiVersion": "1.0.0",
        "legacyUnversionedApi": true,
        "capabilities": gateway_capabilities(
            // Not when this gateway's agents cannot reach /mcp (its loopback
            // listener could not be bound).
            state.config.mcp.enabled && crate::mcp::serves_agents(&state.config.listen),
            state.config.history.checkpoints(),
            herdr_core_ready(&state.config),
        ),
        "planes": planes,
        "kept_terminals": kept_terminals(&state.config),
        "serverId": state.config.server_id,
        "label": state.current_label(),
        "transportSecurity": {
            "protection": transport_protection(&state.config),
            // Was hardcoded `false`, on a gateway whose default is
            // `transport_encryption: required` and which had just decrypted
            // the request asking. A client that reads this field to decide
            // whether it needs to seal would have read a gateway that does
            // seal as one that does not, and downgraded itself.
            "applicationLayerEncryption": application_layer_encryption,
            "httpsRecommended": !state.config.public_url.starts_with("https://")
        },
        "backend": primary_metadata.unwrap_or(Value::Null),
        "backends": backends,
        "herdr": legacy_herdr.unwrap_or_else(|| json!({ "connected": false }))
    }))
}

pub(crate) fn transport_protection(config: &Config) -> &'static str {
    if config.public_url.starts_with("https://") {
        return "https";
    }
    let Ok(listen) = config.listen.parse::<SocketAddr>() else {
        return "unknown";
    };
    if listen.ip().is_loopback() {
        return "local-only";
    }
    match listen.ip() {
        std::net::IpAddr::V4(ip) if is_tailscale_ipv4(ip) => "tailscale-wireguard",
        _ => "unencrypted-http",
    }
}

pub(crate) fn is_tailscale_ipv4(ip: std::net::Ipv4Addr) -> bool {
    let octets = ip.octets();
    octets[0] == 100 && (64..=127).contains(&octets[1])
}

pub(crate) static SESSION_METADATA_CACHE: std::sync::OnceLock<
    Mutex<HashMap<String, CachedMetadata>>,
> = std::sync::OnceLock::new();

pub(crate) async fn session_metadata(session: &SessionConfig) -> (Value, Value) {
    let cache = SESSION_METADATA_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    // Keyed by where the session's server is too: a session id reused for
    // another socket (a config reload, or another gateway in the same
    // process, as tests run) must not be answered for the old one.
    let key = format!(
        "{}\n{:?}\n{}",
        session.id, session.backend, session.socket_path
    );
    if let Ok(cache) = cache.lock() {
        if let Some((seen, answer)) = cache.get(&key) {
            if seen.elapsed() < SESSION_LIVENESS_TTL {
                return answer.clone();
            }
        }
    }
    let answer = session_metadata_uncached(session).await;
    if let Ok(mut cache) = cache.lock() {
        // Bounded by the configured sessions, which is a handful; the sweep is
        // only here so a config reload cannot leave an entry behind for ever.
        cache.retain(|_, (seen, _)| seen.elapsed() < SESSION_LIVENESS_TTL);
        cache.insert(key, (std::time::Instant::now(), answer.clone()));
    }
    answer
}

pub(crate) async fn session_metadata_uncached(session: &SessionConfig) -> (Value, Value) {
    let backend = terminal_backend(session);
    backend_metadata(session, backend.as_ref()).await
}

/// `connected` is the live answer: herdr-core's `metadata()` is its `hello`.
/// The answer rides `session_metadata`'s one-second cache, so a server started
/// later reads as connected on the next poll, with no gateway restart.
pub(crate) async fn backend_metadata(
    session: &SessionConfig,
    backend: &dyn TerminalBackend,
) -> (Value, Value) {
    match backend.metadata().await {
        Ok(metadata) => {
            if backend_came_back(&session.id) {
                tracing::info!("terminal backend for session {} answers again", session.id);
            }
            // Asked here so it rides the same short-lived cache as the
            // version: discovery is polled, and on tmux this is a process.
            let keyboard = backend.keyboard(&metadata).await.ok().flatten();
            // The legacy `herdr` compatibility envelope older Apps read
            // (`connected` must be true and `compatible` not false); its
            // protocol fields describe no Herdr any more.
            let compatibility_protocol = metadata.protocol.unwrap_or(HERDR_PROTOCOL_MIN);
            let mut compatibility = json!({
                "connected": true,
                "version": metadata.version,
                "protocol": compatibility_protocol,
                "compatible": true,
                "supportedProtocolMin": HERDR_PROTOCOL_MIN,
                // `null` is the ceiling: explicitly open-ended, which a client
                // can tell apart from a gateway too old to send the field.
                "supportedProtocolMax": Value::Null,
            });
            if let (Some(object), Some(response)) = (
                compatibility.as_object_mut(),
                metadata.compatibility_response,
            ) {
                object.insert("response".into(), response);
            }
            (
                json!({
                    "kind": metadata.kind,
                    "connected": true,
                    "version": metadata.version,
                    "protocol": metadata.protocol,
                    "keyboard": keyboard,
                }),
                compatibility,
            )
        }
        Err(err) => {
            // Discovery polls this about once a second per client, so a backend
            // that stays down would write the same warning every second for as
            // long as it is down. Warned once when it goes down; debug after.
            if backend_went_down(&session.id) {
                tracing::warn!(
                    "terminal metadata request failed for session {} (backend={}, endpoint={}): {err}; \
                     further failures are logged at debug until it answers again",
                    session.id,
                    session.backend.as_str(),
                    backend_endpoint(session),
                );
            } else {
                tracing::debug!(
                    "terminal metadata request failed for session {}: {err}",
                    session.id
                );
            }
            (
                json!({ "kind": session.backend, "connected": false }),
                json!({ "connected": false, "error": "Terminal backend is unavailable" }),
            )
        }
    }
}

/// Sessions whose backend failed its last metadata request, so a backend that
/// stays down is warned about once rather than on every discovery poll.
static DOWN_SESSIONS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Whether this failure is the first since the session's backend last answered.
fn backend_went_down(session_id: &str) -> bool {
    let Ok(mut down) = DOWN_SESSIONS.lock() else {
        return true;
    };
    if down.iter().any(|seen| seen == session_id) {
        return false;
    }
    down.push(session_id.to_owned());
    true
}

/// Whether this answer ends a run of failures for the session's backend.
fn backend_came_back(session_id: &str) -> bool {
    let Ok(mut down) = DOWN_SESSIONS.lock() else {
        return false;
    };
    let before = down.len();
    down.retain(|seen| seen != session_id);
    down.len() != before
}

/// How much of "there's something to actually look at" a configured session
/// offers, most useful first. `GET /api/sessions` orders by this instead of a
/// fixed backend rank, because the app reads `sessions[0]` and shows no
/// picker -- whichever backend actually has something in it is the one that
/// needs to be first, and only the gateway is in a position to know which
/// that is on any given request.
///
/// Declared top-to-bottom in the order it should sort, so deriving `Ord`
/// gives exactly the "most significant first" comparison the endpoint wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum SessionLiveness {
    HasPanes,
    Empty,
    Unreachable,
}

/// How long `GET /api/sessions` waits on a single backend before counting it
/// as unreachable. A dead socket that refuses the connection resolves this
/// fast on its own; this bound exists for the backend that accepts a
/// connection and then never answers, which would otherwise hang the whole
/// endpoint on one dead session.
pub(crate) const SESSION_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Turn a `list_panes` call into a liveness bucket, bounded by `timeout`.
///
/// Takes the future rather than a backend or a `SessionConfig` so it can be
/// exercised with a canned outcome -- immediate success with or without
/// panes, immediate failure, or a future that never resolves -- without
/// standing up a real Herdr or tmux backend.
pub(crate) async fn session_liveness(
    list_panes: BackendFuture<'_, Vec<Pane>>,
    timeout: Duration,
) -> SessionLiveness {
    match tokio::time::timeout(timeout, list_panes).await {
        Ok(Ok(panes)) if !panes.is_empty() => SessionLiveness::HasPanes,
        Ok(Ok(_)) => SessionLiveness::Empty,
        Ok(Err(_)) | Err(_) => SessionLiveness::Unreachable,
    }
}

/// `GET /api/sessions` ordering key: liveness first (has panes, then
/// empty-but-reachable, then unreachable), and the order they appear in the
/// config as the tiebreaker between otherwise-equal entries.
///
/// The tiebreaker used to be the backend kind, tmux always ahead of herdr, and
/// that made `muqun-gateway backend default` a lie: it moves an entry to the
/// front of `config.sessions`, which nothing then read. On a machine where
/// both backends are live -- which is what fixing tmux made ordinary -- the
/// reader had no way at all to say which one their phone should open, and the
/// answer moved on them whenever a probe was slow.
///
/// Config order is the reader's own statement of preference, so it is what
/// breaks the tie. Liveness still outranks it: a session that is down does not
/// get to be first just because somebody once preferred it.
///
/// Pure and independent of any backend, so every bucket -- including "every
/// configured session is unreachable" -- gets a fast, deterministic unit
/// test instead of depending on a live tmux or Herdr server.
pub(crate) fn session_order_key(
    index: usize,
    liveness: SessionLiveness,
) -> (SessionLiveness, usize) {
    (liveness, index)
}

/// How long a liveness verdict is reused before the backends are probed again.
///
/// `GET /api/sessions` and `/health` both order by liveness, every phone asks
/// on its own schedule, and every ask costs each configured backend two
/// commands -- which on tmux are two processes. Five devices polling twelve
/// seconds apart therefore probed roughly twice a second between them, for an
/// answer that is the same answer.
///
/// Short enough that a backend going down is reflected within a second, which
/// is far inside the window any client would notice; long enough that a burst
/// of clients asking at once is answered once.
pub(crate) const SESSION_LIVENESS_TTL: Duration = Duration::from_millis(1000);

/// Every configured session, ordered exactly as `GET /api/sessions` presents
/// them: liveness first, config position as the tiebreaker.
///
/// Shared with `gateway_metadata` so the "primary" session it describes for
/// `/health` and `/api/meta` is always the same one a client that reads
/// `sessions[0]` from `/api/sessions` actually connects to. Two copies of
/// this ordering agreeing by construction is the only way to keep them
/// agreeing at all -- a second, independently-written rank is a second place
/// for the two endpoints to drift apart.
///
/// Orders, never filters: every configured session stays in the result, even
/// when nothing is reachable, so a client that reads only the first entry
/// never sees `undefined` where it used to see a session.
pub(crate) async fn ordered_sessions(state: &AppState) -> Vec<&SessionConfig> {
    if let Some(order) = state
        .session_liveness
        .lock()
        .ok()
        .and_then(|cache| cache.fresh(Instant::now(), SESSION_LIVENESS_TTL))
    {
        // Recorded as indices rather than ids so a config reload cannot make a
        // stale entry name a session that is no longer there.
        if order.len() == state.config.sessions.len() {
            return order
                .into_iter()
                .filter_map(|index| state.config.sessions.get(index))
                .collect();
        }
    }
    let liveness =
        futures::future::join_all(state.config.sessions.iter().map(|session| async move {
            let backend = terminal_backend(session);
            let probe = async move { backend.list_panes_for_liveness().await };
            session_liveness(Box::pin(probe), SESSION_PROBE_TIMEOUT).await
        }))
        .await;
    let mut order: Vec<usize> = (0..state.config.sessions.len()).collect();
    order.sort_by_key(|&index| session_order_key(index, liveness[index]));
    if let Ok(mut cache) = state.session_liveness.lock() {
        cache.reachable = state
            .config
            .sessions
            .iter()
            .zip(&liveness)
            .map(|(session, live)| (session.id.clone(), *live != SessionLiveness::Unreachable))
            .collect();
        cache.record(order.clone(), Instant::now());
    }
    order
        .into_iter()
        .map(|index| &state.config.sessions[index])
        .collect()
}

/// The last liveness ordering and when it was taken. See
/// [`SESSION_LIVENESS_TTL`].
#[derive(Default)]
pub(crate) struct SessionLivenessCache {
    pub(crate) taken: Option<(Instant, Vec<usize>)>,
    pub(crate) reachable: HashMap<String, bool>,
}

impl SessionLivenessCache {
    pub(crate) fn fresh(&self, now: Instant, ttl: Duration) -> Option<Vec<usize>> {
        self.taken
            .as_ref()
            .filter(|(at, _)| now.duration_since(*at) < ttl)
            .map(|(_, order)| order.clone())
    }

    pub(crate) fn record(&mut self, order: Vec<usize>, now: Instant) {
        self.taken = Some((now, order));
    }
}

#[cfg(test)]
mod tests {
    use crate::backend::{BackendError, Pane};
    use crate::*;

    #[test]
    fn a_liveness_verdict_is_reused_only_inside_its_window() {
        // Five phones polling on their own schedules asked every backend the
        // same question about twice a second between them, and on tmux each
        // ask is two processes.
        let mut cache = SessionLivenessCache::default();
        let t0 = Instant::now();
        assert_eq!(cache.fresh(t0, SESSION_LIVENESS_TTL), None);

        cache.record(vec![1, 0], t0);
        assert_eq!(
            cache.fresh(t0 + Duration::from_millis(500), SESSION_LIVENESS_TTL),
            Some(vec![1, 0])
        );
        // Past the window the backends are asked again, so a session that
        // actually went down is reflected rather than remembered.
        assert_eq!(
            cache.fresh(t0 + SESSION_LIVENESS_TTL, SESSION_LIVENESS_TTL),
            None
        );
    }

    #[test]
    fn liveness_outranks_config_position_in_the_sessions_ordering_key() {
        use SessionLiveness::{Empty, HasPanes, Unreachable};
        // Liveness is the significant digit and config position is only the
        // tiebreaker: index 0 is the reader's preferred entry, and even so,
        // being down loses to a live session further down the list.
        assert!(session_order_key(1, HasPanes) < session_order_key(0, Empty));
        assert!(session_order_key(1, HasPanes) < session_order_key(0, Unreachable));
        assert!(session_order_key(1, Empty) < session_order_key(0, Unreachable));
    }

    /// The behaviour `muqun-gateway backend default` promises, and did not
    /// have: whichever entry the reader put first wins a tie, whatever kind of
    /// backend it is. Replaces a test that asserted tmux always won, which is
    /// what made the command a no-op.
    #[test]
    fn the_configured_order_breaks_ties_at_every_liveness_level() {
        for liveness in [
            SessionLiveness::HasPanes,
            SessionLiveness::Empty,
            SessionLiveness::Unreachable,
        ] {
            assert!(
                session_order_key(0, liveness) < session_order_key(1, liveness),
                "the first configured session should win a tie when both are {liveness:?}"
            );
        }
    }

    /// Sorting a full session list by the key, including every configured
    /// session staying present when none of them are reachable -- ordering
    /// must never turn into filtering.
    #[test]
    fn sorting_by_the_key_orders_without_dropping_anyone() {
        let sessions = [
            liveness_session("herdr-empty", BackendKind::HerdrCore),
            liveness_session("tmux-dead", BackendKind::HerdrCore),
            liveness_session("herdr-live", BackendKind::HerdrCore),
            liveness_session("tmux-empty", BackendKind::HerdrCore),
        ];
        let liveness = [
            SessionLiveness::Empty,
            SessionLiveness::Unreachable,
            SessionLiveness::HasPanes,
            SessionLiveness::Empty,
        ];
        let mut order: Vec<usize> = (0..sessions.len()).collect();
        order.sort_by_key(|&index| session_order_key(index, liveness[index]));
        let ids: Vec<&str> = order
            .iter()
            .map(|&index| sessions[index].id.as_str())
            .collect();
        // Liveness first; among the two equally-empty entries the one
        // configured earlier wins, which is the reader's stated preference
        // rather than a rule about backend kinds.
        assert_eq!(
            ids,
            vec!["herdr-live", "herdr-empty", "tmux-empty", "tmux-dead"]
        );
        assert_eq!(
            order.len(),
            sessions.len(),
            "every session stays in the list"
        );
    }

    /// All-unreachable is the case that matters most: a client reading only
    /// `sessions[0]` must still get a session back, not `undefined`.
    #[test]
    fn every_session_survives_when_all_are_unreachable() {
        let sessions = [
            liveness_session("a", BackendKind::HerdrCore),
            liveness_session("b", BackendKind::HerdrCore),
            liveness_session("c", BackendKind::HerdrCore),
        ];
        let mut order: Vec<usize> = (0..sessions.len()).collect();
        order.sort_by_key(|&index| session_order_key(index, SessionLiveness::Unreachable));
        assert_eq!(order.len(), 3);
        // All equally unreachable, so the configured order stands -- ordering
        // must never turn into filtering, and it must not reshuffle either.
        let ids: Vec<&str> = order
            .iter()
            .map(|&index| sessions[index].id.as_str())
            .collect();
        assert_eq!(ids, vec!["a", "b", "c"]);
    }

    #[tokio::test]
    async fn session_liveness_reports_panes_present() {
        let panes = vec![Pane {
            history_identity: None,
            id: BackendPaneId::new("p1"),
            terminal_id: None,
            workspace_id: BackendWorkspaceId::new("w1"),
            tab_id: BackendTabId::new("t1"),
            label: None,
            terminal_title: None,
            cwd: None,
            focused: false,
            width: None,
            height: None,
            revision: None,
            foreground_command: None,
            agent: None,
            max_offset_from_bottom: None,
            viewport_rows: None,
            alternate_on: None,
            cursor_x: None,
            cursor_y: None,
            shell_pid: None,
        }];
        let outcome = session_liveness(
            Box::pin(async move { Ok(panes) }),
            Duration::from_millis(50),
        )
        .await;
        assert_eq!(outcome, SessionLiveness::HasPanes);
    }

    #[tokio::test]
    async fn session_liveness_reports_reachable_but_empty() {
        let outcome = session_liveness(
            Box::pin(async { Ok(Vec::new()) }),
            Duration::from_millis(50),
        )
        .await;
        assert_eq!(outcome, SessionLiveness::Empty);
    }

    #[tokio::test]
    async fn session_liveness_reports_unreachable_on_a_backend_error() {
        let outcome = session_liveness(
            Box::pin(async { Err(BackendError::Unavailable) }),
            Duration::from_millis(50),
        )
        .await;
        assert_eq!(outcome, SessionLiveness::Unreachable);
    }

    /// The case a failed connect does not cover: a backend that accepts and
    /// then never answers must not hang `GET /api/sessions` -- it has to be
    /// discovered by timeout.
    #[tokio::test]
    async fn session_liveness_reports_unreachable_on_timeout_without_waiting_for_the_probe() {
        let outcome = session_liveness(
            Box::pin(async {
                tokio::time::sleep(Duration::from_secs(3600)).await;
                Ok(Vec::new())
            }),
            Duration::from_millis(20),
        )
        .await;
        assert_eq!(outcome, SessionLiveness::Unreachable);
    }

    /// End to end through the real handler: a herdr session that actually has
    /// a pane outranks a tmux session configured but not running -- the
    /// motivating regression for this card, where the app reads
    /// `sessions[0]` and the old static tmux-first order pointed it at the
    /// dead backend.
    #[tokio::test]
    async fn sessions_endpoint_puts_a_live_backend_ahead_of_a_configured_but_dead_one() {
        let herdr = FakePaneListHerdr::start(json!([
            { "pane_id": "p1", "workspace_id": "w1", "tab_id": "t1" }
        ]));
        let mut state = test_state("admin", vec![test_device("d1", "token")]);
        state.config.sessions = vec![
            SessionConfig {
                id: "tmux-dead".into(),
                label: "tmux".into(),
                socket_path: std::env::temp_dir()
                    .join(format!("tmux-absent-{}.sock", uuid::Uuid::new_v4()))
                    .to_string_lossy()
                    .into_owned(),
                backend: BackendKind::HerdrCore,
            },
            herdr.session("herdr-live"),
        ];

        let response = sessions(State(state), bearer_headers("token"))
            .await
            .unwrap();
        assert_eq!(session_ids(&response.0), vec!["herdr-live", "tmux-dead"]);
        assert_eq!(response.0["sessions"][0]["connected"], true);
        assert_eq!(response.0["sessions"][1]["connected"], false);
    }

    /// The dual-backend defect the final review caught: with tmux dead (or
    /// merely empty) and herdr live, the app connects to whichever session
    /// `GET /api/sessions` leads with -- but it validates that connection
    /// against the metadata `/health`/`/api/meta` describe as "primary".
    /// Before this fix `gateway_metadata` always read
    /// `config.sessions.first()`, which is stored order (tmux-first) and
    /// ignores liveness entirely, so it kept describing the dead tmux
    /// session -- whose `session_metadata` hardcodes `compatible: true` --
    /// while the app was actually talking to herdr. The version fence
    /// `assertSupportedHerdr` exists to enforce was defeated for exactly this
    /// configuration. `gateway_metadata`'s primary must agree with
    /// `sessions()`'s first entry.
    #[tokio::test]
    async fn gateway_metadata_primary_agrees_with_the_sessions_endpoint() {
        let herdr = FakePaneListHerdr::start(json!([
            { "pane_id": "p1", "workspace_id": "w1", "tab_id": "t1" }
        ]));
        let mut state = test_state("admin", vec![test_device("d1", "token")]);
        state.config.sessions = vec![
            SessionConfig {
                id: "tmux-dead".into(),
                label: "tmux".into(),
                socket_path: std::env::temp_dir()
                    .join(format!("tmux-absent-{}.sock", uuid::Uuid::new_v4()))
                    .to_string_lossy()
                    .into_owned(),
                backend: BackendKind::HerdrCore,
            },
            herdr.session("herdr-live"),
        ];

        let metadata = gateway_metadata(&state, false).await.unwrap();
        assert_eq!(metadata["backend"]["sessionId"], "herdr-live");
        assert_eq!(metadata["backend"]["kind"], json!(BackendKind::HerdrCore));
    }

    /// Ordering must never turn into filtering: every configured session is
    /// still in the response when none of them are reachable, so a client
    /// reading `sessions[0]` finds a session object instead of `undefined`.
    #[tokio::test]
    async fn sessions_endpoint_keeps_every_session_when_nothing_is_reachable() {
        let mut state = unreachable_state();
        state.config.sessions.push(SessionConfig {
            id: "tmux-also-dead".into(),
            label: "tmux".into(),
            socket_path: std::env::temp_dir()
                .join(format!("tmux-absent-{}.sock", uuid::Uuid::new_v4()))
                .to_string_lossy()
                .into_owned(),
            backend: BackendKind::HerdrCore,
        });
        let configured = state.config.sessions.len();
        let preferred = state.config.sessions[0].id.clone();

        let response = sessions(State(state), bearer_headers("token"))
            .await
            .unwrap();
        let ids = session_ids(&response.0);
        assert_eq!(ids.len(), configured, "no session drops out of the list");
        // Both are genuinely SessionLiveness::Unreachable here -- the herdr
        // entry via a refused connection, the tmux entry via
        // `probe_reachable` catching the same "no such file or directory"
        // that `list_output` would otherwise fold into an empty topology
        // (see `probe_reachable_tells_no_server_apart_from_list_panes_reporting_empty`
        // in `backend/tmux.rs`). So this genuinely exercises the tiebreak
        // between two unreachable entries, not an accident of tmux
        // misreporting as merely empty -- and the tiebreak is now the order
        // the reader configured, so the first entry stays first.
        assert_eq!(ids[0], preferred);
    }

    /// The regression `sessions_endpoint_keeps_every_session_when_nothing_is_reachable`
    /// could not have caught on its own: before `probe_reachable`, a tmux
    /// session pointed at a socket nothing is listening on classified as
    /// `SessionLiveness::Empty` (via `list_output`'s "no server is an empty
    /// topology" masking), not `Unreachable`. That happened to still sort
    /// tmux first against an `Unreachable` herdr entry -- Empty outranks
    /// Unreachable regardless of the tiebreak -- so the bug was invisible
    /// there. Pairing the dead tmux session with a *reachable-but-empty*
    /// herdr session instead exposes it directly: a herdr session that is
    /// genuinely `Empty` must outrank a tmux session that is genuinely
    /// `Unreachable`, which only holds if tmux's "no server" case is actually
    /// classified as `Unreachable` and not conflated with `Empty`.
    #[tokio::test]
    async fn sessions_endpoint_ranks_a_reachable_empty_backend_ahead_of_a_dead_tmux_one() {
        let empty_herdr = FakePaneListHerdr::start(json!([]));
        let mut state = test_state("admin", vec![test_device("d1", "token")]);
        state.config.sessions = vec![
            SessionConfig {
                id: "tmux-dead".into(),
                label: "tmux".into(),
                socket_path: std::env::temp_dir()
                    .join(format!("tmux-absent-{}.sock", uuid::Uuid::new_v4()))
                    .to_string_lossy()
                    .into_owned(),
                backend: BackendKind::HerdrCore,
            },
            empty_herdr.session("herdr-empty"),
        ];

        let response = sessions(State(state), bearer_headers("token"))
            .await
            .unwrap();
        assert_eq!(session_ids(&response.0), vec!["herdr-empty", "tmux-dead"]);
    }

    /// A reachable session with no panes open still outranks an unreachable
    /// one, and still trails a session that actually has something in it.
    #[tokio::test]
    async fn sessions_endpoint_ranks_reachable_empty_between_live_and_dead() {
        let empty_herdr = FakePaneListHerdr::start(json!([]));
        let busy_herdr = FakePaneListHerdr::start(json!([
            { "pane_id": "p1", "workspace_id": "w1", "tab_id": "t1" }
        ]));
        let mut state = test_state("admin", vec![test_device("d1", "token")]);
        state.config.sessions = vec![
            empty_herdr.session("empty"),
            SessionConfig {
                id: "dead".into(),
                label: "dead".into(),
                socket_path: std::env::temp_dir()
                    .join(format!("herdr-absent-{}.sock", uuid::Uuid::new_v4()))
                    .to_string_lossy()
                    .into_owned(),
                backend: BackendKind::HerdrCore,
            },
            busy_herdr.session("busy"),
        ];

        let response = sessions(State(state), bearer_headers("token"))
            .await
            .unwrap();
        assert_eq!(session_ids(&response.0), vec!["busy", "empty", "dead"]);
    }

    /// `transportSecurity.applicationLayerEncryption` was hardcoded `false`,
    /// on a gateway whose default is `transport_encryption: required` and
    /// which had just decrypted the request asking the question. A client
    /// reading this field to decide whether it needs to seal would have read
    /// a gateway that does seal as one that does not.
    ///
    /// It is a property of the *device*: one paired while encryption was
    /// disabled holds no transport key and is authorised on its bearer token
    /// alone (in `required` mode it is refused until it pairs again).
    #[tokio::test]
    async fn the_metadata_says_whether_this_device_actually_seals_its_requests() {
        let sealed_token = "sealed-device";
        let plain_token = "plain-device";
        let mut sealed = test_device("phone-sealed", sealed_token);
        sealed.transport_key = Some(generate_token());
        let plain = test_device("phone-plain", plain_token);
        let state = test_state("admin", vec![sealed, plain]);

        assert!(device_seals_its_transport(&state, "phone-sealed"));
        assert!(!device_seals_its_transport(&state, "phone-plain"));
        assert!(!device_seals_its_transport(&state, "phone-gone"));

        for encrypted in [true, false] {
            let metadata = gateway_metadata(&state, encrypted).await.unwrap();
            assert_eq!(
                metadata["transportSecurity"]["applicationLayerEncryption"],
                json!(encrypted)
            );
        }
    }

    #[test]
    fn transport_metadata_distinguishes_tls_tailscale_and_plain_http() {
        let mut config = test_config("token");
        config.public_url = "https://host.tailnet.ts.net".into();
        config.listen = "127.0.0.1:23847".into();
        assert_eq!(transport_protection(&config), "https");

        config.public_url = "http://host.tailnet.ts.net:23847".into();
        config.listen = "100.118.124.50:23847".into();
        assert_eq!(transport_protection(&config), "tailscale-wireguard");

        config.listen = "0.0.0.0:23847".into();
        assert_eq!(transport_protection(&config), "unencrypted-http");
    }

    /// The checkpoint capability means "enabled": an App offers restart-surviving
    /// history only on a gateway whose storage is `sqlite`.
    #[tokio::test]
    async fn the_history_checkpoint_capability_follows_the_storage_setting() {
        assert!(!API_CAPABILITIES.contains(&HISTORY_CHECKPOINT_CAPABILITY));
        let supported = crate::terminal::backend::PROCESS_IDENTITY_SUPPORTED;
        assert_eq!(
            supported,
            cfg!(any(target_os = "linux", target_os = "macos"))
        );
        assert_eq!(
            gateway_capabilities(false, true, false).contains(&HISTORY_CHECKPOINT_CAPABILITY),
            supported,
            "sqlite storage announces checkpoints only where identity is verifiable"
        );
        assert!(!gateway_capabilities(false, false, false).contains(&HISTORY_CHECKPOINT_CAPABILITY));
        for (storage, capture, announced) in [
            (crate::platform::config::HistoryStorage::Memory, true, false),
            (
                crate::platform::config::HistoryStorage::Sqlite,
                false,
                false,
            ),
            (crate::platform::config::HistoryStorage::Sqlite, true, true),
        ] {
            let mut state = crate::test_state("admin", Vec::new());
            state.config.history.storage = storage;
            state.config.history.capture = capture;
            let meta = gateway_metadata(&state, false).await.unwrap();
            for capability in [
                "pane_captured_history",
                "pane_captured_history_segments_v1",
                "push_token_owner_binding_v1",
            ] {
                assert!(meta["capabilities"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|c| c == capability));
            }
            let listed = meta["capabilities"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c == HISTORY_CHECKPOINT_CAPABILITY);
            assert_eq!(listed, announced && supported, "{storage:?} {capture}");
        }
    }

    #[test]
    fn a_backend_that_stays_down_is_warned_about_once() {
        let session = "metadata-test-down-once";
        assert!(super::backend_went_down(session));
        assert!(!super::backend_went_down(session));
        assert!(!super::backend_went_down(session));
        assert!(super::backend_came_back(session));
        assert!(!super::backend_came_back(session));
        assert!(
            super::backend_went_down(session),
            "a second outage is warned about again"
        );
        assert!(super::backend_came_back(session));
    }
}
