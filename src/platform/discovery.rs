//! Discovery and capability negotiation for the Terminal and Agents planes.
//!
//! Provides structured runtime capability inspection across:
//! 1. The Terminal Plane: multiplexers, PTY backends, and terminal features.
//! 2. The Agents Plane: status of each agent, its models, modes, and features.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::backend::BackendKind;
use crate::{ordered_sessions, session_capabilities, session_metadata, AppState};

/// Whether one agent can be used right now
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentAvailability {
    /// Health has no live upstream observation; full discovery can probe it.
    Unknown,
    Connected,
    Reachable,
    Offline,
    Disabled,
    NotInstalled,
    Unconfigured,
    /// The agent answers but speaks a protocol this gateway cannot drive.
    Unsupported,
}

/// Metadata describing one discovered or configured agent
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentDiscoveryInfo {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub status: AgentAvailability,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Why the agent is not usable, when the status alone does not say
    /// (today only with `unsupported`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub models: Vec<AgentModelInfo>,
    pub modes: Vec<AgentModeInfo>,
    pub features: AgentFeatures,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentModelInfo {
    pub id: String,
    pub name: String,
    pub provider_id: String,
    pub supports_reasoning: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasoning_effort_tiers: Vec<String>,
    #[serde(default, flatten, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentModeInfo {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, flatten, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Convert domain ModelInfo into discovered AgentModelInfo
pub fn model_info_to_agent_model(model: &crate::agents::domain::ModelInfo) -> AgentModelInfo {
    let mut reasoning_effort_tiers = Vec::new();
    let mut supports_reasoning = false;

    if let Some(ref variants) = model.variants {
        for v in variants {
            if let Some(ref effort) = v.reasoning_effort {
                supports_reasoning = true;
                if !reasoning_effort_tiers.contains(effort) {
                    reasoning_effort_tiers.push(effort.clone());
                }
            }
        }
    }

    crate::agents::domain::order_efforts(&mut reasoning_effort_tiers, |tier| Some(tier.as_str()));

    AgentModelInfo {
        id: model.id.clone(),
        name: model.name.clone(),
        provider_id: model.provider_id.clone(),
        supports_reasoning,
        reasoning_effort_tiers,
        extra: BTreeMap::new(),
    }
}

/// Convert domain ModeInfo into discovered AgentModeInfo
pub fn mode_info_to_agent_mode(mode: &crate::agents::domain::ModeInfo) -> AgentModeInfo {
    AgentModeInfo {
        id: mode.id.clone(),
        name: mode.name.clone(),
        description: mode.description.clone(),
        extra: BTreeMap::new(),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentFeatures {
    pub streaming: bool,
    pub reasoning_effort: bool,
    pub model_selection: bool,
    pub tool_approvals: bool,
    pub worktrees: bool,
    pub revert: bool,
    /// Revert goes through `POST …/revert/stage` and commit; when false the
    /// agent only reverts in one step and staging answers `501`.
    pub staged_revert: bool,
    pub inbox: bool,
    /// The agent has modes (personas or presets) to pick from.
    pub modes: bool,
    pub skills: bool,
    pub slash_commands: bool,
    pub compaction: bool,
    pub background_shells: bool,
    pub attachments: bool,
    /// Attachments reach the agent as host paths listed in the prompt text,
    /// not as native file parts; the agent reads them with its own tools.
    pub attachments_by_path: bool,
    #[serde(default, flatten, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// The Agents Plane discovery model
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentPlaneDiscovery {
    pub supported: bool,
    pub agents: Vec<AgentDiscoveryInfo>,
    pub features: AgentPlaneFeatures,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentPlaneFeatures {
    pub multi_agent: bool,
    pub catalog_aggregation: bool,
    pub session_routing: bool,
}

/// Terminal backend info in discovery
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalBackendDiscoveryInfo {
    pub session_id: String,
    pub label: String,
    pub kind: String,
    pub connected: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    pub capabilities: Vec<String>,
    /// The key names `send-keys` delivers on this backend. Absent while the
    /// backend is unreachable, and from gateways that predate it; the app then
    /// falls back to its own check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyboard: Option<crate::backend::KeyboardVocabulary>,
    /// What reads this backend serves. Defaulted when absent, so a newer app
    /// reading an older gateway sees every flag `false` and keeps its own
    /// behaviour.
    #[serde(default)]
    pub features: TerminalBackendFeatures,
}

/// Per-backend read features, beside `keyboard`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalBackendFeatures {
    /// Older history can be pulled: by range (`start`/`end`) where
    /// `range_reads` is true, otherwise by re-reading a longer tail
    /// (`lines=N`). The app hides pull-to-load-more when this is `false`.
    pub paged_history: bool,
    /// Ranged `recent-unwrapped` reads (`start`/`end` on the pane output
    /// route) are served. false on herdr, which pages by a longer tail.
    pub range_reads: bool,
    /// Terminals only: no terminal agents (spawn, task delegation to a pane
    /// agent, agent prompts) on this backend -- herdr-core. Absent (false) from
    /// older gateways, whose every backend runs them.
    #[serde(default)]
    pub terminals_only: bool,
}

impl TerminalBackendFeatures {
    /// tmux serves a range on every version the gateway supports -- the
    /// wrap snap that needs tmux 3.7 is best-effort and never fails the read.
    /// herdr's `pane.read` takes no range (see `herdr_pane_output`) but its
    /// history still pages by re-reading a longer tail, so it gets
    /// `paged_history` without `range_reads`. A backend that is not connected
    /// serves nothing.
    pub(crate) fn for_backend(kind: BackendKind, connected: bool) -> Self {
        Self {
            paged_history: connected,
            range_reads: connected && kind == BackendKind::Tmux,
            terminals_only: kind == BackendKind::HerdrCore,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalFeatures {
    /// Frozen pagination of bounded Gateway captures, not native ranged reads.
    /// Segment support is negotiated via `pane_captured_history_segments_v1`
    /// in the gateway-wide capability list, independently of storage mode.
    #[serde(default)]
    pub captured_history: bool,
    pub multi_window: bool,
    pub split_pane: bool,
    pub raw_pty: bool,
    pub pane_shortcuts: bool,
    pub pane_context: bool,
    pub git_diff: bool,
    /// `vcs/files`, `vcs/file` and `vcs/discard` on a pane: the agent
    /// sessions' Changes routes, in the pane's cwd. Build-wide, like
    /// `pane_shortcuts`.
    pub vcs_files: bool,
}

/// The Terminal Plane discovery model
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalPlaneDiscovery {
    pub supported: bool,
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_backend: Option<String>,
    pub backends: Vec<TerminalBackendDiscoveryInfo>,
    pub features: TerminalFeatures,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub degraded_reason: Option<String>,
}

/// The SSH Plane discovery model
///
/// Advertises the app-side transport, not a gateway subsystem: the phone can
/// open its own SSH connection to a host and tunnel the gateway's loopback
/// port. The gateway implements no SSH client or server.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SshPlaneDiscovery {
    pub supported: bool,
    pub tunnel_supported: bool,
    pub push_token_supported: bool,
    #[serde(default, flatten, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Discovered multi-plane structure across Terminal, Agents, and SSH planes
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveryPlanes {
    pub terminal: TerminalPlaneDiscovery,
    pub agents: AgentPlaneDiscovery,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh: Option<SshPlaneDiscovery>,
    #[serde(default, flatten, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra: BTreeMap<String, Value>,
}

/// Build terminal plane discovery from current app state
pub(crate) async fn build_terminal_plane_discovery(state: &AppState) -> TerminalPlaneDiscovery {
    let ordered = ordered_sessions(state).await;
    let primary = ordered.first().copied();

    let mut backends = Vec::with_capacity(state.config.sessions.len());
    let mut any_connected = false;

    for session in &state.config.sessions {
        let (metadata, _) = session_metadata(session).await;
        let is_connected = metadata
            .get("connected")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        any_connected |= is_connected;

        let capabilities = session_capabilities(
            session.backend,
            is_connected,
            metadata.get("version").and_then(Value::as_str),
        );

        backends.push(TerminalBackendDiscoveryInfo {
            session_id: session.id.clone(),
            label: session.label.clone(),
            kind: session.backend.as_str().to_owned(),
            connected: is_connected,
            version: metadata
                .get("version")
                .and_then(Value::as_str)
                .map(String::from),
            protocol: metadata
                .get("protocol")
                .and_then(Value::as_str)
                .map(String::from),
            capabilities: capabilities.into_iter().map(String::from).collect(),
            keyboard: metadata
                .get("keyboard")
                .cloned()
                .and_then(|keyboard| serde_json::from_value(keyboard).ok()),
            features: TerminalBackendFeatures::for_backend(session.backend, is_connected),
        });
    }

    let supported = !state.config.sessions.is_empty();
    let degraded_reason = if state.config.sessions.is_empty() {
        Some("no_terminal_backend_configured".to_string())
    } else if !any_connected {
        Some("all_terminal_backends_disconnected".to_string())
    } else {
        None
    };

    let has_pty = backends
        .iter()
        .any(|b| matches!(b.kind.as_str(), "tmux" | "pty" | "herdr" | "herdr-core"));

    TerminalPlaneDiscovery {
        supported,
        mode: "auto".to_string(),
        active_backend: primary.map(|s| s.backend.as_str().to_owned()),
        backends,
        features: TerminalFeatures {
            captured_history: true,
            multi_window: supported,
            split_pane: supported,
            raw_pty: has_pty,
            pane_shortcuts: supported,
            // Build-wide, like `vcs_files`: both are in `API_CAPABILITIES` and
            // read the pane's cwd, not the backend. They used to be looked up in
            // the per-session capability lists, which never carry them, so
            // discovery said `false` on every gateway that served them.
            pane_context: supported,
            git_diff: supported,
            vcs_files: supported,
        },
        degraded_reason,
    }
}

/// Build combined discovery planes
pub(crate) async fn build_discovery_planes(state: &AppState) -> DiscoveryPlanes {
    let terminal = build_terminal_plane_discovery(state).await;
    let mut agents = state.agent_runtime.discover_agents().await;
    agents.order_for_picker();
    discovery_planes(terminal, agents)
}

/// Health reports local runtime readiness, never provider catalogs or probes.
/// Full provider discovery remains on `/api/discovery` and `/api/capabilities`.
pub(crate) async fn build_health_planes(state: &AppState) -> DiscoveryPlanes {
    let terminal = build_terminal_plane_discovery(state).await;
    let agents = state.agent_runtime.health_snapshot().await;
    discovery_planes(terminal, agents)
}

fn discovery_planes(
    terminal: TerminalPlaneDiscovery,
    agents: AgentPlaneDiscovery,
) -> DiscoveryPlanes {
    // The SSH plane is the app's transport, not a gateway subsystem: the phone
    // opens its own SSH connection and tunnels this gateway's loopback port, so
    // the same HTTP API answers on the far side. These flags only tell the app
    // what that transport can carry; nothing here implements SSH.
    let ssh = SshPlaneDiscovery {
        supported: true,
        tunnel_supported: true,
        push_token_supported: true,
        extra: BTreeMap::new(),
    };
    DiscoveryPlanes {
        terminal,
        agents,
        ssh: Some(ssh),
        extra: BTreeMap::new(),
    }
}

/// Usable providers precede unavailable ones; Codex then OpenCode lead the
/// ready group. An unavailable Codex does not displace an existing fallback.
pub(crate) fn order_agents(agents: &mut [AgentDiscoveryInfo]) {
    let preference = crate::agents::runtime::AGENT_PREFERENCE;
    agents.sort_by_key(|agent| {
        let ready = agent.enabled
            && matches!(
                agent.status,
                AgentAvailability::Connected | AgentAvailability::Reachable
            );
        let rank = if agent.id == "codex" && !ready {
            usize::MAX
        } else {
            preference
                .iter()
                .position(|id| *id == agent.id)
                .unwrap_or(preference.len())
        };
        (!ready, rank)
    });
}

impl AgentPlaneDiscovery {
    /// Use the runtime's ordering for HTTP discovery as well as CLI discovery.
    fn order_for_picker(&mut self) {
        order_agents(&mut self.agents);
    }

    /// Drop what only a paired device should learn: where each agent
    /// listens and which version it runs.
    pub fn redact_endpoints(&mut self) {
        for agent in &mut self.agents {
            agent.endpoint = None;
            agent.version = None;
        }
    }
}

/// `"hidden"` when the owner hid agent `kind` from the App's new-session
/// list (`agent_visibility` in config.json), otherwise `"auto"`.
pub(crate) fn agent_visibility(visibility: &BTreeMap<String, String>, kind: &str) -> &'static str {
    if visibility.get(kind).is_some_and(|value| value == "hidden") {
        "hidden"
    } else {
        "auto"
    }
}

/// Which list of the App's new-session picker an agent goes in: `"more"`
/// when it is hidden, turned off or not installed, otherwise `"default"`
/// (ready, needs setup, not running, needs update).
pub(crate) fn agent_picker(visibility: &str, enabled: bool, status: &str) -> &'static str {
    if visibility == "hidden" || !enabled || matches!(status, "disabled" | "not_installed") {
        "more"
    } else {
        "default"
    }
}

/// An agent that was not signed in the last time a session was opened reads
/// as needing setup, with `signInFailedAtMs`, until a later open succeeds or
/// the owner asks to check again (`POST /api/agents/{kind}/signin-check`).
/// Discovery does not start the agent to ask again.
fn mark_signin_failure(agent: &mut Value, failed_at_ms: Option<u64>) {
    let usable = matches!(agent["status"].as_str(), Some("connected" | "reachable"));
    let Some(at) = failed_at_ms.filter(|_| usable) else {
        return;
    };
    let name = agent["name"].as_str().unwrap_or("the agent").to_owned();
    agent["status"] = json!("unconfigured");
    agent["reason"] = json!(format!(
        "Not signed in the last time a session was opened; sign in to {name} on this computer, then check again"
    ));
    agent["signInFailedAtMs"] = json!(at);
}

/// An agent whose models are only known inside a live session (ACP agents)
/// lists the ones its last session showed, from the same agent version, so
/// the App can offer model and effort before the first prompt. Claude Code,
/// Cursor and Antigravity start on first use, so after a restart there is no
/// manager yet: the version discovery read from the binary stands for it.
async fn fill_cached_models(state: &AppState, id: &str, agent: &mut Value) {
    let version = match state.agent_runtime.manager_for_agent(id).await {
        Some(manager) => manager.version(),
        None => agent["version"].as_str().map(str::to_owned),
    };
    let Some(version) = version else {
        return;
    };
    let Some(models) =
        crate::agents::session_defaults::cached_models(&state.db, id, &version).await
    else {
        return;
    };
    let models: Vec<AgentModelInfo> = models.iter().map(model_info_to_agent_model).collect();
    agent["features"]["modelSelection"] = json!(!models.is_empty());
    agent["features"]["reasoningEffort"] = json!(models
        .iter()
        .any(|model| !model.reasoning_effort_tiers.is_empty()));
    agent["models"] = json!(models);
}

/// Build complete capability discovery response. An unauthenticated caller
/// gets each agent's id, kind, status and features, without endpoints or versions.
pub(crate) async fn build_discovery(state: &AppState, _sealed: bool, authenticated: bool) -> Value {
    let terminal = build_terminal_plane_discovery(state).await;
    let mut agents = state.agent_runtime.discovery_snapshot().await;
    agents.order_for_picker();
    let mut planes = discovery_planes(terminal, agents);
    if !authenticated {
        planes.agents.redact_endpoints();
    }
    let collaboration_somewhere = planes.terminal.backends.iter().any(|b| {
        b.capabilities
            .iter()
            .any(|c| c == crate::AGENT_COLLABORATION_CAPABILITY)
    });
    let legacy_capabilities: Vec<String> = crate::gateway_capabilities(
        collaboration_somewhere,
        state.config.mcp.enabled && crate::mcp::serves_agents(&state.config.listen),
        state.config.history.checkpoints(),
        crate::platform::metadata::herdr_core_ready(&state.config),
    )
    .into_iter()
    .map(String::from)
    .collect();

    // What `POST /api/tasks` can do for each agent, beside its features,
    // and where the App's new-session picker lists it. Visibility is read
    // from config.json now, so `manage`, the CLI and the App's own change
    // apply on the next discovery without a restart.
    let visibility = crate::load_config(None)
        .map(|config| config.agent_visibility)
        .unwrap_or_else(|_| state.config.agent_visibility.clone());
    let mut planes = serde_json::to_value(&planes).unwrap_or(Value::Null);
    if let Some(agents) = planes
        .pointer_mut("/agents/agents")
        .and_then(Value::as_array_mut)
    {
        for agent in agents {
            let id = agent["id"].as_str().unwrap_or_default().to_owned();
            agent["ledgerDelivery"] =
                json!(crate::tasks::routes::ledger_delivery_names(state, &id).await);
            let shown = agent_visibility(&visibility, agent["kind"].as_str().unwrap_or(&id));
            agent["visibility"] = json!(shown);
            agent["picker"] = json!(agent_picker(
                shown,
                agent["enabled"].as_bool().unwrap_or(true),
                agent["status"].as_str().unwrap_or_default(),
            ));
            if let Some(manager) = state.agent_runtime.manager_for_agent(&id).await {
                mark_signin_failure(agent, manager.agent().signin_failure());
            }
            if agent["models"].as_array().is_some_and(Vec::is_empty) {
                fill_cached_models(state, &id, agent).await;
            }
        }
    }
    json!({
        "transport_versions": crate::connectivity::transport::SUPPORTED_VERSIONS,
        "ok": true,
        "gatewayVersion": env!("CARGO_PKG_VERSION"),
        "apiVersion": crate::GATEWAY_API_VERSION,
        "apiMajor": crate::GATEWAY_API_MAJOR,
        "platform": std::env::consts::OS,
        // Instance generation: changes on every gateway restart, when every
        // pane's scrollback buffer starts over. Not redacted -- it is a
        // random id that says nothing but "this is a different process".
        "generation": &*state.generation,
        "serverId": state.config.server_id,
        "label": state.current_label(),
        // What `POST /api/uploads` takes, for the app to say on a 413. Two
        // numbers, the same for everyone.
        "uploads": {
            "maxBytes": crate::platform::uploads::MAX_UPLOAD_BYTES,
            "maxVideoBytes": crate::platform::uploads::MAX_VIDEO_UPLOAD_BYTES,
            "timeoutMs": 180_000,
            "idleTimeoutMs": 60_000,
            "maxConcurrentPerDevice": 1,
            // Larger files, sent as many small requests: `POST
            // /api/uploads/chunked`. The fields above are unchanged.
            "chunked": {
                "chunkBytes": crate::platform::chunked_uploads::CHUNK_BYTES,
                "maxBytes": crate::platform::uploads::MAX_UPLOAD_BYTES,
                "maxVideoBytes": crate::platform::chunked_uploads::MAX_CHUNKED_VIDEO_BYTES,
                "maxConcurrentPerDevice": crate::platform::chunked_uploads::MAX_CHUNKED_PER_DEVICE,
            },
        },
        "fileRanges": { "maxBytes": crate::platform::file_ranges::MAX_FILE_RANGE_BYTES, "validator": "x-muqun-file-version" },
        "terminalInput": { "maxTextBytes": crate::MAX_SEND_TEXT_BYTES, "maxKeys": crate::MAX_SEND_KEYS },
        "planes": planes,
        // Not redacted for anyone: a path and a protocol number say nothing
        // an unauthenticated caller could not learn by trying the upgrade.
        "transports": transports_discovery(
            state
                .config
                .mcp
                .enabled
                .then(crate::mcp::hosts::helper_for_this_gateway)
                .as_deref(),
        ),
        "capabilities": legacy_capabilities,
    })
}

/// The App-facing transports beyond plain HTTP, keyed by name. An App that
/// does not know a key ignores it and keeps using HTTP and SSE. `mcp_helper`
/// is the token helper command while MCP is enabled.
pub fn transports_discovery(mcp_helper: Option<&str>) -> Value {
    let mut transports = json!({
        "websocket": {
            "path": crate::agents::ws_routes::WS_PATH,
            "protocol": crate::agents::ws_routes::WS_PROTOCOL,
        },
    });
    if let Some(helper) = mcp_helper {
        // Loopback only; agents on this machine, not the App. The helper
        // command is a name, not a secret.
        transports["mcp"] = json!({
            "path": crate::mcp::MCP_PATH,
            "loopback_only": true,
            "token_helper": helper,
        });
    }
    transports
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_remembered_sign_in_failure_reads_as_needs_setup_only_on_a_usable_agent() {
        for (status, failure, want_status, marked) in [
            ("reachable", Some(7), "unconfigured", true),
            ("connected", Some(7), "unconfigured", true),
            ("reachable", None, "reachable", false),
            ("not_installed", Some(7), "not_installed", false),
            ("disabled", Some(7), "disabled", false),
        ] {
            let mut agent = json!({"id": "qoder", "name": "Qoder CLI", "status": status});
            mark_signin_failure(&mut agent, failure);
            assert_eq!(agent["status"], want_status, "{status} {failure:?}");
            assert_eq!(agent.get("signInFailedAtMs").is_some(), marked);
            assert_eq!(
                agent["reason"]
                    .as_str()
                    .is_some_and(|r| r.contains("sign in to Qoder CLI")),
                marked
            );
        }
    }

    /// After a restart an ACP agent that starts on first use has no manager;
    /// discovery still lists its last session's models (with their thinking
    /// tiers) for the version it read from the binary, and no other.
    #[tokio::test]
    async fn an_unstarted_acp_agent_lists_its_cached_models_for_its_binary_version() {
        let state = crate::test_state("admin", Vec::new());
        let mut catalog: crate::agents::domain::AgentCatalog = serde_json::from_value(json!({
            "models": [{"id": "flash", "name": "Flash", "provider_id": "antigravity",
                        "variants": [{"id": "low", "reasoning_effort": "low"},
                                     {"id": "high", "reasoning_effort": "high"}]}],
            "modes": [], "mcp": []
        }))
        .unwrap();
        crate::agents::session_defaults::with_cached_models(
            &state.db,
            "antigravity",
            Some("1.4.12".into()),
            &mut catalog,
        )
        .await;
        assert!(state
            .agent_runtime
            .manager_for_agent("antigravity")
            .await
            .is_none());
        for (version, listed) in [
            (json!("1.4.12"), true),
            (json!("1.5.0"), false),
            (Value::Null, false),
        ] {
            let mut agent = json!({"id": "antigravity", "version": version, "models": [],
                                   "features": {"modelSelection": false, "reasoningEffort": false}});
            fill_cached_models(&state, "antigravity", &mut agent).await;
            assert_eq!(agent["features"]["modelSelection"], listed, "{version}");
            assert_eq!(agent["features"]["reasoningEffort"], listed, "{version}");
            assert_eq!(
                agent["models"].as_array().unwrap().len(),
                usize::from(listed)
            );
        }
    }

    #[tokio::test]
    async fn picker_prefers_ready_codex_then_opencode_without_changing_provider_metadata() {
        for status in [AgentAvailability::Connected, AgentAvailability::Reachable] {
            let mut plane = crate::agents::AgentRuntime::disabled()
                .discover_agents()
                .await;
            let codex = plane.agents.iter_mut().find(|a| a.id == "codex").unwrap();
            codex.enabled = true;
            codex.status = status;
            let metadata: BTreeMap<_, _> = plane
                .agents
                .iter()
                .map(|agent| (agent.id.clone(), serde_json::to_value(agent).unwrap()))
                .collect();
            plane.order_for_picker();
            assert_eq!(
                plane
                    .agents
                    .iter()
                    .map(|a| a.id.as_str())
                    .collect::<Vec<_>>(),
                [
                    "codex",
                    "opencode",
                    "deepseek",
                    "t3",
                    "fx",
                    "qoder",
                    "pi",
                    "claude",
                    "antigravity",
                    "cursor",
                    "copilot"
                ]
            );
            for agent in &plane.agents {
                assert_eq!(serde_json::to_value(agent).unwrap(), metadata[&agent.id]);
            }
            let once = serde_json::to_value(&plane).unwrap();
            plane.order_for_picker();
            assert_eq!(serde_json::to_value(&plane).unwrap(), once);
        }
    }

    #[tokio::test]
    async fn picker_does_not_promote_unavailable_or_disabled_codex() {
        for (status, enabled) in [
            (AgentAvailability::Offline, true),
            (AgentAvailability::Disabled, false),
            (AgentAvailability::NotInstalled, true),
            (AgentAvailability::Unconfigured, true),
            (AgentAvailability::Unsupported, true),
            (AgentAvailability::Connected, false),
            (AgentAvailability::Reachable, false),
        ] {
            let mut plane = crate::agents::AgentRuntime::disabled()
                .discover_agents()
                .await;
            let codex = plane.agents.iter_mut().find(|a| a.id == "codex").unwrap();
            codex.enabled = enabled;
            codex.status = status;
            let opencode = plane
                .agents
                .iter_mut()
                .find(|a| a.id == "opencode")
                .unwrap();
            opencode.enabled = true;
            opencode.status = AgentAvailability::Connected;
            plane.order_for_picker();
            assert_eq!(
                plane
                    .agents
                    .iter()
                    .map(|a| a.id.as_str())
                    .collect::<Vec<_>>(),
                [
                    "opencode",
                    "deepseek",
                    "t3",
                    "fx",
                    "qoder",
                    "pi",
                    "claude",
                    "antigravity",
                    "cursor",
                    "copilot",
                    "codex"
                ]
            );
        }
    }

    #[tokio::test]
    async fn picker_prefers_connected_fallback_over_unavailable_primary_choices() {
        let mut plane = crate::agents::AgentRuntime::disabled()
            .discover_agents()
            .await;
        let t3 = plane.agents.iter_mut().find(|a| a.id == "t3").unwrap();
        t3.enabled = true;
        t3.status = AgentAvailability::Connected;
        plane.order_for_picker();
        assert_eq!(plane.agents[0].id, "t3");
        assert_eq!(plane.agents.last().unwrap().id, "codex");
    }

    #[tokio::test]
    async fn picker_without_codex_preserves_other_provider_order_and_entries() {
        let mut plane = crate::agents::AgentRuntime::disabled()
            .discover_agents()
            .await;
        plane.agents.retain(|a| a.id != "codex");
        plane.agents.reverse();
        plane.order_for_picker();
        assert_eq!(
            plane
                .agents
                .iter()
                .map(|a| a.id.as_str())
                .collect::<Vec<_>>(),
            [
                "opencode",
                "deepseek",
                "t3",
                "fx",
                "qoder",
                "pi",
                "claude",
                "antigravity",
                "cursor",
                "copilot"
            ]
        );
    }

    #[tokio::test]
    async fn session_pages_discovery_preserves_runtime_provider_flags() {
        let state = crate::test_state("admin", Vec::new());
        let discovery = build_discovery(&state, false, true).await;
        assert!(discovery["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("agent_session_pages_v1")));
        let agents = discovery["planes"]["agents"]["agents"].as_array().unwrap();
        for (id, supported) in [("opencode", true), ("deepseek", false), ("t3", false)] {
            let agent = agents.iter().find(|agent| agent["id"] == id).unwrap();
            let pagination = agent["features"]["sessionPagination"].as_bool();
            if id == "t3" {
                assert_eq!(pagination.unwrap_or(false), supported, "{id}");
            } else {
                assert_eq!(pagination, Some(supported), "{id}");
            }
            assert!(
                agent["features"].get("extra").is_none(),
                "flags are flattened"
            );
        }
    }

    #[tokio::test]
    async fn timeline_earlier_discovery_declares_only_the_implementing_adapters() {
        let state = crate::test_state("admin", Vec::new());
        let discovery = build_discovery(&state, false, true).await;
        assert!(discovery["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("agent_timeline_earlier_v1")));
        let agents = discovery["planes"]["agents"]["agents"].as_array().unwrap();
        for (id, supported) in [
            ("opencode", true),
            ("deepseek", true),
            ("t3", false),
            ("codex", true),
        ] {
            let agent = agents.iter().find(|agent| agent["id"] == id).unwrap();
            assert_eq!(agent["features"]["timelineEarlier"], supported, "{id}");
            assert!(agent["features"].get("timeline_earlier").is_none());
            assert!(agent["features"].get("extra").is_none());
            // Only OpenCode can list what an "always" answer agreed to; the
            // App hides that list for the others instead of showing it empty.
            assert_eq!(
                agent["features"]["savedPermissions"],
                id == "opencode",
                "{id}"
            );
        }
    }

    #[tokio::test]
    async fn captured_segments_and_push_ownership_are_discovered_in_both_storage_modes() {
        for storage in [
            crate::platform::config::HistoryStorage::Memory,
            crate::platform::config::HistoryStorage::Sqlite,
        ] {
            let mut state = crate::test_state("admin", Vec::new());
            state.config.history.storage = storage;
            let discovery = super::build_discovery(&state, false, true).await;
            for capability in [
                "pane_captured_history",
                "pane_captured_history_segments_v1",
                "push_token_owner_binding_v1",
            ] {
                assert!(discovery["capabilities"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|c| c == capability));
            }
            assert_eq!(
                discovery["planes"]["terminal"]["features"]["capturedHistory"],
                true
            );
        }
    }

    #[test]
    fn transports_announce_mcp_only_when_enabled() {
        let on = transports_discovery(Some(crate::mcp::hosts::HELPER));
        assert_eq!(
            on["mcp"],
            json!({
                "path": "/mcp",
                "loopback_only": true,
                "token_helper": "muqun-gateway mcp token-helper",
            })
        );
        assert!(on["websocket"].is_object());
        assert!(transports_discovery(None).get("mcp").is_none());
        let custom = transports_discovery(Some("muqun-gateway mcp token-helper --config-dir /c"));
        assert_eq!(
            custom["mcp"]["token_helper"],
            "muqun-gateway mcp token-helper --config-dir /c"
        );
    }

    #[test]
    fn mcp_server_capability_follows_the_config() {
        assert!(!crate::API_CAPABILITIES.contains(&"mcp_server"));
        assert!(crate::gateway_capabilities(false, true, false, false).contains(&"mcp_server"));
        assert!(!crate::gateway_capabilities(false, false, false, false).contains(&"mcp_server"));
    }

    #[test]
    fn agent_discovery_info_serializes_with_camel_case() {
        let info = AgentDiscoveryInfo {
            id: "deepseek".to_string(),
            name: "DeepSeek".to_string(),
            kind: "deepseek".to_string(),
            status: AgentAvailability::Connected,
            enabled: true,
            endpoint: Some("http://127.0.0.1:3080".to_string()),
            version: Some("0.1.0".to_string()),
            reason: None,
            models: vec![
                AgentModelInfo {
                    id: "deepseek-chat".to_string(),
                    name: "DeepSeek Chat (V3)".to_string(),
                    provider_id: "deepseek".to_string(),
                    supports_reasoning: false,
                    reasoning_effort_tiers: Vec::new(),
                    extra: BTreeMap::new(),
                },
                AgentModelInfo {
                    id: "deepseek-reasoner".to_string(),
                    name: "DeepSeek Reasoner (R1)".to_string(),
                    provider_id: "deepseek".to_string(),
                    supports_reasoning: true,
                    reasoning_effort_tiers: vec!["low".to_string(), "high".to_string()],
                    extra: BTreeMap::new(),
                },
            ],
            modes: vec![AgentModeInfo {
                id: "deepseek".to_string(),
                name: "DeepSeek Assistant".to_string(),
                description: None,
                extra: BTreeMap::new(),
            }],
            features: AgentFeatures {
                streaming: true,
                reasoning_effort: true,
                model_selection: true,
                tool_approvals: true,
                worktrees: false,
                revert: false,
                staged_revert: false,
                inbox: false,
                modes: true,
                skills: false,
                slash_commands: false,
                compaction: false,
                background_shells: false,
                attachments: true,
                attachments_by_path: true,
                extra: BTreeMap::new(),
            },
        };

        let val = serde_json::to_value(&info).expect("serializes");
        assert_eq!(val["id"], "deepseek");
        assert_eq!(val["status"], "connected");
        assert_eq!(val["models"][0]["supportsReasoning"], false);
        assert_eq!(val["models"][0]["providerId"], "deepseek");
        assert!(val["models"][0].get("reasoningEffortTiers").is_none());
        assert_eq!(val["models"][1]["supportsReasoning"], true);
        assert_eq!(
            val["models"][1]["reasoningEffortTiers"],
            json!(["low", "high"])
        );
        assert_eq!(val["features"]["reasoningEffort"], true);
        assert_eq!(val["features"]["attachments"], true);
        assert_eq!(val["features"]["attachmentsByPath"], true);
    }

    #[test]
    fn paged_history_and_range_reads_follow_the_backend() {
        let f = |kind, connected| {
            let f = TerminalBackendFeatures::for_backend(kind, connected);
            (f.paged_history, f.range_reads)
        };
        assert_eq!(f(BackendKind::Tmux, true), (true, true));
        // herdr pages by a longer tail; its `pane.read` has no range.
        assert_eq!(f(BackendKind::Herdr, true), (true, false));
        assert_eq!(f(BackendKind::Tmux, false), (false, false));
        assert_eq!(f(BackendKind::Herdr, false), (false, false));

        // An older gateway's backend entry, without the field, reads as
        // "cannot page" rather than failing to parse.
        let legacy: TerminalBackendDiscoveryInfo = serde_json::from_value(json!({
            "sessionId": "s1", "label": "t", "kind": "tmux", "connected": true,
            "capabilities": []
        }))
        .unwrap();
        assert!(!legacy.features.paged_history);
        assert!(!legacy.features.range_reads);
    }

    #[test]
    fn terminal_plane_discovery_serializes_with_camel_case() {
        let info = TerminalPlaneDiscovery {
            supported: true,
            mode: "auto".to_string(),
            active_backend: Some("tmux".to_string()),
            backends: vec![TerminalBackendDiscoveryInfo {
                session_id: "s1".to_string(),
                label: "Terminal 1".to_string(),
                kind: "tmux".to_string(),
                connected: true,
                version: Some("3.3a".to_string()),
                protocol: None,
                capabilities: vec!["agent_collaboration".to_string()],
                keyboard: Some(crate::backend::KeyboardVocabulary::new(
                    &crate::backend::NamedKey::ALL,
                    true,
                )),
                features: TerminalBackendFeatures::for_backend(BackendKind::Tmux, true),
            }],
            features: TerminalFeatures {
                captured_history: true,
                multi_window: true,
                split_pane: true,
                raw_pty: true,
                pane_shortcuts: true,
                pane_context: true,
                git_diff: true,
                vcs_files: true,
            },
            degraded_reason: None,
        };

        let val = serde_json::to_value(&info).expect("serializes");
        assert_eq!(val["supported"], true);
        assert_eq!(val["activeBackend"], "tmux");
        assert_eq!(val["backends"][0]["sessionId"], "s1");
        assert_eq!(val["backends"][0]["keyboard"]["version"], 1);
        assert_eq!(val["backends"][0]["keyboard"]["extended"], true);
        assert_eq!(val["backends"][0]["features"]["pagedHistory"], true);
        assert_eq!(val["backends"][0]["features"]["rangeReads"], true);
        assert_eq!(
            val["backends"][0]["keyboard"]["modifiers"],
            json!(["ctrl", "alt", "shift"])
        );
        assert_eq!(val["backends"][0]["keyboard"]["bases"][0], "enter");
        assert_eq!(val["features"]["multiWindow"], true);
        assert_eq!(val["features"]["capturedHistory"], true);
        assert_eq!(val["features"]["gitDiff"], true);
        assert_eq!(val["features"]["vcsFiles"], true);
        assert!(val.get("degradedReason").is_none());
    }

    #[test]
    fn headless_terminal_plane_reports_degraded_reason() {
        let info = TerminalPlaneDiscovery {
            supported: false,
            mode: "none".to_string(),
            active_backend: None,
            backends: Vec::new(),
            features: TerminalFeatures {
                captured_history: true,
                multi_window: false,
                split_pane: false,
                raw_pty: false,
                pane_shortcuts: false,
                pane_context: false,
                git_diff: false,
                vcs_files: false,
            },
            degraded_reason: Some("no_terminal_backend_configured".to_string()),
        };

        let val = serde_json::to_value(&info).expect("serializes");
        assert_eq!(val["supported"], false);
        assert_eq!(val["degradedReason"], "no_terminal_backend_configured");
    }

    #[test]
    fn multi_plane_discovery_serializes_terminal_agents_and_ssh() {
        let planes = DiscoveryPlanes {
            terminal: TerminalPlaneDiscovery {
                supported: true,
                mode: "auto".to_string(),
                active_backend: Some("tmux".to_string()),
                backends: Vec::new(),
                features: TerminalFeatures {
                    captured_history: true,
                    multi_window: true,
                    split_pane: true,
                    raw_pty: true,
                    pane_shortcuts: true,
                    pane_context: true,
                    git_diff: true,
                    vcs_files: true,
                },
                degraded_reason: None,
            },
            agents: AgentPlaneDiscovery {
                supported: true,
                agents: Vec::new(),
                features: AgentPlaneFeatures {
                    multi_agent: true,
                    catalog_aggregation: true,
                    session_routing: true,
                },
            },
            ssh: Some(SshPlaneDiscovery {
                supported: true,
                tunnel_supported: true,
                push_token_supported: true,
                extra: BTreeMap::new(),
            }),
            extra: BTreeMap::new(),
        };

        let val = serde_json::to_value(&planes).expect("serializes");
        assert_eq!(val["terminal"]["supported"], true);
        // `agents` is the only agent plane key, and it names no active agent.
        let keys = |v: &Value| {
            let mut keys: Vec<_> = v.as_object().unwrap().keys().cloned().collect();
            keys.sort();
            keys
        };
        assert_eq!(keys(&val), ["agents", "ssh", "terminal"]);
        assert_eq!(keys(&val["agents"]), ["agents", "features", "supported"]);
        assert_eq!(val["agents"]["agents"], json!([]));
        assert_eq!(val["agents"]["features"]["multiAgent"], true);
        assert_eq!(val["agents"]["features"]["sessionRouting"], true);
        assert_eq!(val["ssh"]["supported"], true);
        assert_eq!(val["ssh"]["tunnelSupported"], true);
        assert_eq!(val["ssh"]["pushTokenSupported"], true);
    }

    #[tokio::test]
    async fn discovery_announces_the_websocket_transport_to_everyone() {
        let state = crate::test_state("admin", Vec::new());
        for authenticated in [true, false] {
            let body = build_discovery(&state, false, authenticated).await;
            assert_eq!(
                body["transports"]["websocket"],
                json!({ "path": "/api/ws", "protocol": 1 })
            );
            assert!(body["capabilities"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c == "ws_events"));
        }
    }

    #[tokio::test]
    async fn redaction_drops_endpoints_and_versions_but_keeps_status() {
        let mut plane = crate::agents::AgentRuntime::disabled()
            .discover_agents()
            .await;
        let id = plane.agents[0].id.clone();
        plane.agents[0].endpoint = Some("http://127.0.0.1:4096".into());
        plane.agents[0].version = Some("2.0.1".into());
        plane.redact_endpoints();
        let val = serde_json::to_value(&plane).unwrap();
        assert!(val["agents"][0].get("endpoint").is_none());
        assert!(val["agents"][0].get("version").is_none());
        assert_eq!(val["agents"][0]["status"], "disabled");
        assert_eq!(val["agents"][0]["id"], id.as_str());
    }
}
