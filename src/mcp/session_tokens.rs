//! Task-session credentials: the MCP token a session started for another
//! computer's goal is given instead of its agent's shared runtime credential.
//!
//! The token is an ordinary `TokenBinding::Task` row bound to that one task.
//! What it may do is decided from the bound task, never from its label:
//! it reads and completes its own task (and reaches the hub's upstreams a
//! peer task may reach), nothing else ([`ALLOWED_TOOLS`]); it is good only
//! while that task is open and was never reopened from an end
//! (`issue::task_authority`). Its row is revoked when the task ends or is
//! deleted ([`spawn_revoker`], with the token sweep as the fallback), when the
//! session is deleted ([`session_deleted`]), and at the next gateway start,
//! which also fails every such task still open ([`end_after_restart`]): a
//! session started for another computer does not outlive the process that
//! held its credential.
//!
//! Which sessions were started this way is kept in `task_scoped_sessions`
//! (its own namespace, so an older binary still opens the store). The ACP
//! driver asks [`session_isolated`] before it (re)starts a session it has no
//! credential of its own for: such a session never gets the shared one.

use rusqlite::{params, Connection};
use serde_json::{json, Value};

use super::tokens::{AssistantTokenStore, IssuedToken, TokenBinding, PANE_TOKEN_TTL_MS};
use crate::platform::store::sqlite::Migration;
use crate::tasks::domain::{now_ms, TaskBinding, TaskChange, TaskId, TaskState};
use crate::AppState;

pub(crate) const MIGRATION: Migration = Migration {
    namespace: "task_session_credentials",
    steps: &["CREATE TABLE task_scoped_sessions(
  agent_id TEXT NOT NULL, asid TEXT NOT NULL, task_id TEXT NOT NULL,
  created_ms INTEGER NOT NULL, PRIMARY KEY (agent_id, asid));"],
};

/// The end of a task-session token's label: `"<agent> (task session)"`.
const LABEL_SUFFIX: &str = " (task session)";

/// What a task-session token may call. `tasks.read` and `tasks.complete`
/// answer only for its own task; the hub tools apply the scope a task from
/// another computer has there (`hub::resolve_caller_scope`).
pub(crate) const ALLOWED_TOOLS: &[&str] = &[
    "tasks.read",
    "tasks.complete",
    "skills.read",
    "hub.search_tools",
    "hub.call_tool",
];

/// The summary of a task from another computer that a gateway restart ended.
pub(crate) const RESTARTED: &str = "the gateway restarted while this task from another computer \
     ran; its session was stopped and its credential revoked";

/// A token for the session `agent_id` starts for `task`, and the ACP
/// `mcpServers` that carry it.
pub(crate) async fn mint(
    state: &AppState,
    task: &TaskId,
    agent_id: &str,
) -> anyhow::Result<(IssuedToken, Value)> {
    let issued = state
        .mcp_tokens
        .issue(
            TokenBinding::Task {
                task_id: task.0.clone(),
            },
            format!("{agent_id}{LABEL_SUFFIX}"),
            PANE_TOKEN_TTL_MS,
        )
        .await?;
    let servers = json!([{
        "type": "http",
        "name": super::hosts::SERVER_NAME,
        "url": super::local_url(&state.config.listen),
        "headers": [{ "name": "Authorization", "value": format!("Bearer {}", issued.token) }],
    }]);
    Ok((issued, servers))
}

/// The agent a task-session token's label names (tool-name spelling only,
/// never authority).
pub(crate) fn agent_of_label(label: &str) -> Option<&str> {
    label.strip_suffix(LABEL_SUFFIX)
}

/// Record that `asid` of `agent_id` was started with `task`'s own credential.
pub(crate) async fn record(
    state: &AppState,
    agent_id: &str,
    asid: &str,
    task: &TaskId,
) -> anyhow::Result<()> {
    let (agent, asid, task) = (agent_id.to_owned(), asid.to_owned(), task.0.clone());
    state
        .db
        .call(move |c| {
            c.execute(
                "INSERT INTO task_scoped_sessions(agent_id, asid, task_id, created_ms) \
                 VALUES(?1, ?2, ?3, ?4) ON CONFLICT(agent_id, asid) DO UPDATE SET \
                 task_id = excluded.task_id",
                params![agent, asid, task, now_ms() as i64],
            )?;
            Ok(())
        })
        .await
}

/// Whether `asid` of `agent_id` was started with a task's own credential.
pub(crate) fn scoped_session(c: &Connection, agent_id: &str, asid: &str) -> anyhow::Result<bool> {
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM task_scoped_sessions WHERE agent_id = ?1 AND asid = ?2)",
        params![agent_id, asid],
        |row| row.get::<_, bool>(0),
    )?)
}

/// Whether session `asid` of `agent_id` must never be given the agent's
/// shared credential: it was started with a task's own, or it is restricted
/// (it ran work from another computer or an unattributed assistant).
pub(crate) fn session_isolated(c: &Connection, agent_id: &str, asid: &str) -> anyhow::Result<bool> {
    if scoped_session(c, agent_id, asid)? {
        return Ok(true);
    }
    Ok(crate::tasks::store_sqlite::runtime_block(c, agent_id)?
        .is_some_and(|block| block.sessions.iter().any(|s| s == asid)))
}

/// Revoke every live token bound to `task`. How many.
pub(crate) async fn revoke_for_task(tokens: &dyn AssistantTokenStore, task: &str) -> usize {
    let binding = TokenBinding::Task {
        task_id: task.to_owned(),
    };
    match tokens.revoke_binding(&binding).await {
        Ok(revoked) => revoked,
        Err(error) => {
            tracing::warn!(%error, "could not revoke a task's MCP tokens");
            0
        }
    }
}

/// The agent session `asid` of `agent_id` was deleted: the tokens of the
/// tasks bound to it go now, not when the reconcile fails those tasks.
pub(crate) async fn session_deleted(state: &AppState, agent_id: &str, asid: &str) {
    let (agent, id) = (agent_id.to_owned(), asid.to_owned());
    let tasks = state
        .db
        .call(move |c| {
            let mut query = c.prepare(
                "SELECT task_id FROM task_scoped_sessions WHERE agent_id = ?1 AND asid = ?2",
            )?;
            let rows = query
                .query_map(params![agent, id], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
        .unwrap_or_default();
    for task in tasks {
        revoke_for_task(state.mcp_tokens.as_ref(), &task).await;
    }
}

/// At startup, before `/mcp` serves and before the reconcile: every task
/// whose session was started with its own credential and is still open
/// fails with [`RESTARTED`] (its session's process went with the previous
/// gateway and its credential with it), and every task-session token left
/// is revoked.
pub(crate) async fn end_after_restart(state: &AppState) {
    let open: Vec<String> = match state
        .db
        .call(|c| {
            let mut query = c.prepare("SELECT DISTINCT task_id FROM task_scoped_sessions")?;
            let rows = query
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    {
        Ok(ids) => ids,
        Err(error) => {
            tracing::warn!(%error, "could not read the task sessions of the last run");
            Vec::new()
        }
    };
    let mut ended = 0;
    for id in open {
        let id = TaskId(id);
        let Ok(Some(task)) = state.tasks.task(&id).await else {
            continue;
        };
        if task.state.is_terminal() {
            continue;
        }
        let failed = TaskChange {
            to: TaskState::Failed,
            summary: Some(RESTARTED.to_owned()),
            note: Some(RESTARTED.to_owned()),
            source: "gateway_restart".into(),
            ..Default::default()
        };
        if state.tasks.move_to(&id, failed).await.is_ok() {
            ended += 1;
        }
    }
    let mut revoked = 0;
    if let Ok(rows) = state.mcp_tokens.list().await {
        for row in rows {
            if matches!(row.binding, TokenBinding::Task { .. })
                && agent_of_label(&row.label).is_some()
                && matches!(state.mcp_tokens.revoke(&row.id).await, Ok(true))
            {
                revoked += 1;
            }
        }
    }
    if ended + revoked > 0 {
        tracing::info!(
            ended,
            revoked,
            "ended the tasks from other computers the last run left open"
        );
    }
}

/// Revoke a task's tokens as soon as it ends or is deleted. A listener
/// that falls behind runs the token sweep instead.
pub(crate) fn spawn_revoker(state: AppState) {
    let mut events = state.task_events.subscribe();
    tokio::spawn(async move {
        use crate::tasks::events::TaskDomainEvent;
        use tokio::sync::broadcast::error::RecvError;
        loop {
            match events.recv().await {
                Ok(TaskDomainEvent::Updated { task, .. }) if task.state.is_terminal() => {
                    revoke_for_task(state.mcp_tokens.as_ref(), &task.task_id).await;
                }
                Ok(TaskDomainEvent::Deleted { task_id, .. }) => {
                    revoke_for_task(state.mcp_tokens.as_ref(), &task_id).await;
                }
                Ok(_) => {}
                Err(RecvError::Lagged(_)) => {
                    super::issue::sweep_task_tokens(&state).await;
                }
                Err(RecvError::Closed) => return,
            }
        }
    });
}

/// Whether `binding`'s task is one a task-session token may act for: a
/// session delegation (or one not yet bound to its session), open, and
/// never reopened from an end.
pub(crate) fn session_authority(task: &crate::tasks::domain::Task) -> bool {
    matches!(
        task.binding,
        TaskBinding::AgentSession { .. } | TaskBinding::None
    ) && !task.state.is_terminal()
        && task.reopen_count == 0
}
