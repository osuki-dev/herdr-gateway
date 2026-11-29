//! The muqun server handed to the session agents the gateway drives: the
//! same entry `muqun-gateway mcp enable <host>` would write, given to the
//! agent (or, for OpenCode, to the running service) instead of to the
//! user's configuration. Nothing here writes a user file.
//!
//! - OpenCode: the service's runtime API (`PUT /api/experimental/mcp/muqun`
//!   for the task's directory) with an agent-bound token, until the service
//!   restarts; the gateway registers it again before a delegation when it
//!   is not connected. Code Mode is off for it, so `tasks.complete` is a
//!   tool the model sees, not a catalog entry.
//!
//! Off with `mcp.inject_into_agents: false`, or with
//! `mcp.enabled: false`.

use std::path::Path;

use serde_json::json;

use super::hosts::{self, SERVER_NAME};
use crate::agents::ports::agent::AgentPort;
use crate::mcp::tokens::{AssistantTokenStore, TokenBinding};

/// The one sentence a terminal agent started for a task is given out of
/// band, since Claude Code and Codex do not act on a server's instructions:
/// Claude Code's appended system prompt, Codex's `developer_instructions`.
pub(crate) const TASK_SENTENCE: &str = "You were started for a Muqun task: when it is \
     finished call the muqun tool tasks.complete (outcome blocked if you need the user).";

/// [`TASK_SENTENCE`] with the computers the agent may hand work to
/// (`fleet::manifest::prompt_line`) after it, when there are any.
pub(crate) fn task_sentence(fleet: Option<&str>) -> String {
    match fleet {
        Some(fleet) => format!("{TASK_SENTENCE} {fleet}"),
        None => TASK_SENTENCE.to_owned(),
    }
}

/// `goal` with the task sentence after it, for an agent that takes no
/// per-session instruction; the served transcript cuts it again.
pub(crate) fn with_task_sentence(goal: &str, sentence: &str) -> String {
    format!("{goal}\n\n{sentence}")
}

/// How long a token handed to a session agent's service lives: a service
/// that outlives it answers not connected, and the next delegation there
/// registers a fresh one.
const RUNTIME_TOKEN_TTL_MS: u64 = 30 * 24 * 60 * 60 * 1000;

/// The key of the per-session instruction a session agent's task session
/// carries ([`TASK_SENTENCE`]) while its task is open.
pub(crate) const SESSION_INSTRUCTION_KEY: &str = "muqun-task";

/// The label of the tokens minted for OpenCode's runtime registration; an
/// earlier one is revoked when a new one is in use.
pub(crate) const RUNTIME_LABEL: &str = "opencode (started tasks)";

/// Whether agents the gateway starts get the muqun server: MCP on, the
/// switch on, and `/mcp` reachable on this computer's loopback -- the listen
/// address itself, or the loopback listener started beside it.
pub(crate) fn enabled(config: &crate::Config) -> bool {
    config.mcp.enabled
        && config.mcp.inject_into_agents
        && (super::loopback_warning(&config.listen).is_none()
            || super::local_url(&config.listen).starts_with("http://127.0.0.1:"))
}

/// Registration is serialized across new tasks and existing-session replies.
/// Callers requiring computer tools must propagate a refusal before sending.
pub(crate) async fn prepare_session_agent(
    config: &crate::Config,
    tokens: &dyn AssistantTokenStore,
    agent: &dyn AgentPort,
    directory: Option<&str>,
) -> Result<(), crate::agents::ports::agent::AgentError> {
    use crate::agents::ports::agent::AgentError;
    if !enabled(config) || !agent.adds_mcp_servers() {
        return Err(AgentError::InvalidRequest(
            "Computer tools are unavailable for this agent".into(),
        ));
    }
    // Serialize mutations within a provider, without letting an unavailable
    // provider stall registration for a different one.
    static CODEX: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    static DEEPSEEK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    static OTHER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let registering = match agent.kind() {
        "codex" => &CODEX,
        "deepseek" => &DEEPSEEK,
        _ => &OTHER,
    };
    let _one = registering.lock().await;
    // DSH, Pi, and ACP agents receive the Muqun MCP server from their launch
    // overlay, child environment, or session `mcpServers` list. There is no
    // supported runtime registration RPC. Never mint a useless token or
    // restart a user's adopted service while preparing a message.
    if matches!(
        agent.kind(),
        "deepseek" | "claude" | "antigravity" | "cursor" | "copilot" | "fx" | "qoder" | "pi"
    ) {
        return if agent.mcp_server_connected(SERVER_NAME, directory).await? {
            Ok(())
        } else if agent.kind() == "deepseek" {
            Err(crate::agents::adapters::deepseek::mcp::unavailable())
        } else {
            Err(AgentError::NotAvailable(
                "Computer tools are not loaded for this agent".into(),
            ))
        };
    }
    if agent.kind() == "codex" {
        let url = super::local_url(&config.listen);
        let server = json!({
            "url": url,
            "http_headers_helper": format!("{} --agent-id codex", hosts::helper_for_url(&url)),
        });
        return agent.add_mcp_server(SERVER_NAME, &server, directory).await;
    }
    let binding = TokenBinding::Runtime {
        agent_id: agent.kind().to_owned(),
    };
    // Connectivity alone does not prove that the registered credential is
    // current. A revoked, expired or legacy grant must be replaced too.
    let label = runtime_label(directory);
    let previous: Vec<String> = tokens
        .list()
        .await
        .map_err(|_| AgentError::Protocol("Could not read computer tool credentials".into()))?
        .into_iter()
        .filter(|row| row.binding == binding && row.label == label)
        .map(|row| row.id)
        .collect();
    match agent.mcp_server_connected(SERVER_NAME, directory).await {
        Ok(true) if !previous.is_empty() => return Ok(()),
        Ok(true) => {}
        Ok(false) => {}
        Err(error) => {
            tracing::debug!(%error, "could not read the agent's MCP servers");
            return Err(error);
        }
    }
    let issued = match tokens.issue(binding, label, RUNTIME_TOKEN_TTL_MS).await {
        Ok(issued) => issued,
        Err(error) => {
            tracing::warn!(%error, "could not mint the agent's MCP token");
            return Err(AgentError::Protocol(
                "Could not prepare computer tool credentials".into(),
            ));
        }
    };
    let server = json!({
        "type": "remote",
        "url": super::local_url(&config.listen),
        "headers": { "Authorization": format!("Bearer {}", issued.token) },
        "oauth": false,
        "codemode": false,
    });
    match agent.add_mcp_server(SERVER_NAME, &server, directory).await {
        Ok(()) => {
            for id in previous {
                let _ = tokens.revoke(&id).await;
            }
        }
        Err(error) => {
            // The service's answer may echo the request, token included.
            let error = redact_bearer(&error.to_string());
            tracing::warn!(error, "the agent did not take the muqun MCP server");
            let _ = tokens.revoke(&issued.session.token_id).await;
            return Err(AgentError::Protocol(
                "The agent did not accept computer tools".into(),
            ));
        }
    }
    Ok(())
}

/// The label of the token registered for `directory`: [`RUNTIME_LABEL`]
/// and a short digest of the directory, so each directory's registration
/// replaces only its own token.
fn runtime_label(directory: Option<&str>) -> String {
    use sha2::{Digest as _, Sha256};
    let digest = Sha256::digest(directory.unwrap_or("").as_bytes());
    let short: String = digest
        .iter()
        .take(4)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{RUNTIME_LABEL} {short}")
}

/// `text` with any `Bearer <token>` cut to `Bearer …`.
fn redact_bearer(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("Bearer ") {
        out.push_str(&rest[..at + "Bearer ".len()]);
        out.push('…');
        rest = &rest[at + "Bearer ".len()..];
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || "-_.~+/=".contains(c)))
            .unwrap_or(rest.len());
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// At startup with injection off: the tokens earlier registrations handed a
/// session agent's service are revoked, so a registration that outlived the
/// switch answers 401.
pub(crate) async fn startup_cleanup(config: &crate::Config, tokens: &dyn AssistantTokenStore) {
    let on = enabled(config);
    if let Ok(rows) = tokens.list().await {
        // With injection on, only the token minted before tokens were per
        // directory (its label bare) goes; off, every one does.
        let doomed = rows.into_iter().filter(|row| {
            row.label == RUNTIME_LABEL
                || (!on
                    && (row.label.starts_with(RUNTIME_LABEL)
                        || row.label == "codex (runtime)"
                        || row.label == "deepseek (service)"))
        });
        for row in doomed {
            let _ = tokens.revoke(&row.id).await;
        }
    }
    // The launch files older gateways wrote for agents they started in
    // terminal panes; nothing reads them now.
    if let Ok(state) = crate::state_dir() {
        for name in ["mcp-claude.json", "task-instruction.md"] {
            let _ = remove_if_there(&state.join(name)).await;
        }
    }
}

async fn remove_if_there(path: &Path) -> std::io::Result<()> {
    match tokio::fs::remove_file(path).await {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::test_support::{test_state, FakeAgent, FakeMcp};

    #[tokio::test]
    async fn deepseek_reuses_the_host_plugin_without_minting_per_session_tokens() {
        let state = test_state("synthetic-admin", Vec::new());
        let mut agent = FakeAgent::new("deepseek");
        let mcp = std::sync::Arc::new(std::sync::Mutex::new(FakeMcp::default()));
        agent.mcp = Some(mcp.clone());
        assert!(
            prepare_session_agent(&state.config, state.mcp_tokens.as_ref(), &agent, None)
                .await
                .is_err()
        );
        mcp.lock().unwrap().connected = true;
        for directory in [None, Some("/first"), Some("/second")] {
            prepare_session_agent(&state.config, state.mcp_tokens.as_ref(), &agent, directory)
                .await
                .unwrap();
        }
        assert!(state.mcp_tokens.list().await.unwrap().is_empty());
        assert_eq!(mcp.lock().unwrap().added, 0);
    }

    #[test]
    fn a_refusal_that_echoes_the_request_does_not_log_the_token() {
        assert_eq!(
            redact_bearer("bad config {\"Authorization\":\"Bearer abc.DEF-123\"}"),
            "bad config {\"Authorization\":\"Bearer …\"}"
        );
    }

    #[tokio::test]
    async fn a_session_agent_is_given_the_server_once_per_directory() {
        let state = test_state("admin", Vec::new());
        let tokens = state.mcp_tokens.as_ref();
        let live = |label: String| async move {
            tokens
                .list()
                .await
                .unwrap()
                .into_iter()
                .filter(|row| row.label == label)
                .count()
        };
        let mut agent = FakeAgent::new("opencode");
        let mcp = std::sync::Arc::new(std::sync::Mutex::new(FakeMcp::default()));
        agent.mcp = Some(mcp.clone());
        // Not connected: one token for this directory, the server added.
        let _ = prepare_session_agent(&state.config, tokens, &agent, Some("/a")).await;
        assert_eq!(live(runtime_label(Some("/a"))).await, 1);
        assert_eq!(mcp.lock().unwrap().added, 1);
        // Connected: nothing minted, nothing added.
        let _ = prepare_session_agent(&state.config, tokens, &agent, Some("/a")).await;
        assert_eq!(mcp.lock().unwrap().added, 1);
        // Another directory gets its own token; the first one's stays.
        mcp.lock().unwrap().connected = false;
        let _ = prepare_session_agent(&state.config, tokens, &agent, Some("/b")).await;
        assert_eq!(live(runtime_label(Some("/a"))).await, 1);
        assert_eq!(live(runtime_label(Some("/b"))).await, 1);
        // Re-registering a directory replaces only its own token.
        mcp.lock().unwrap().connected = false;
        let _ = prepare_session_agent(&state.config, tokens, &agent, Some("/b")).await;
        assert_eq!(live(runtime_label(Some("/b"))).await, 1);
        // The service refusing: the token just minted is revoked.
        {
            let mut fake = mcp.lock().unwrap();
            fake.connected = false;
            fake.refuse = true;
        }
        let _ = prepare_session_agent(&state.config, tokens, &agent, Some("/c")).await;
        assert_eq!(live(runtime_label(Some("/c"))).await, 0);
        // Injection off: no call at all.
        let mut off = state.config.clone();
        off.mcp.inject_into_agents = false;
        mcp.lock().unwrap().refuse = false;
        let _ = prepare_session_agent(&off, tokens, &agent, Some("/d")).await;
        assert_eq!(live(runtime_label(Some("/d"))).await, 0);
    }
}
