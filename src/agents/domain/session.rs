use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AgentSessionId(pub String);

impl std::fmt::Display for AgentSessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<String> for AgentSessionId {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl From<&str> for AgentSessionId {
    fn from(s: &str) -> Self {
        Self(s.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentSessionStatus {
    Idle,
    Busy,
    Retry,
    Failed,
    /// The run was aborted by the user (`session.execution.interrupted`).
    Interrupted,
    Unknown,
}

/// An error surfaced alongside a status change, from
/// `session.execution.failed`'s `Session.StructuredError`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentErrorInfo {
    pub name: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    /// Provider-supplied retry timing; older Apps may ignore this hint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRef {
    pub provider_id: String,
    pub model_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct TokensUsage {
    pub input: u64,
    pub output: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<u64>,
    /// The part of these totals the session's subagents spent, where the
    /// agent records it apart (Claude Code). Already included above.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagents: Option<Box<TokensUsage>>,
}

impl TokensUsage {
    /// These totals with what the session's subagents spent added, and
    /// that as the subagents' share.
    pub fn with_subagents(&self, subagents: &TokensUsage) -> TokensUsage {
        let mut total = self.moved_on(&TokensUsage::default(), subagents);
        total.subagents = Some(Box::new(subagents.clone()));
        total
    }

    /// These totals plus what was spent from `from` to `to`, counter by
    /// counter (a later sample of the same cumulative or per-call figure).
    pub fn moved_on(&self, from: &TokensUsage, to: &TokensUsage) -> TokensUsage {
        let part = |base: Option<u64>, from: Option<u64>, to: Option<u64>| {
            (base.is_some() || to.is_some()).then(|| {
                base.unwrap_or(0)
                    .saturating_add(to.unwrap_or(0).saturating_sub(from.unwrap_or(0)))
            })
        };
        TokensUsage {
            input: self
                .input
                .saturating_add(to.input.saturating_sub(from.input)),
            output: self
                .output
                .saturating_add(to.output.saturating_sub(from.output)),
            reasoning: part(self.reasoning, from.reasoning, to.reasoning),
            cache_read: part(self.cache_read, from.cache_read, to.cache_read),
            cache_write: part(self.cache_write, from.cache_write, to.cache_write),
            subagents: None,
        }
    }
}

/// Current context occupancy, separate from cumulative session token usage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionContextUsage {
    pub tokens: Option<TokensUsage>,
    pub total_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<serde_json::Value>,
}

/// Repository identity captured by the producer, not a live worktree status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionGitInfo {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin_url: Option<String>,
}

/// The filters `GET /api/session` accepts, in the gateway's own vocabulary.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionQuery {
    pub directory: Option<String>,
    /// A session id to list the children of, or `Some("null")` for top-level
    /// sessions only. OpenCode takes the literal string `null` for that.
    pub parent_id: Option<String>,
    pub limit: Option<usize>,
    /// `asc` or `desc`.
    pub order: Option<String>,
    pub search: Option<String>,
    pub cursor: Option<String>,
}

impl SessionQuery {
    /// Whether a session whose own parent is `parent` passes the `parent_id`
    /// filter. For adapters that list everything they hold and filter locally.
    pub fn keeps_parent(&self, parent: Option<&str>) -> bool {
        match self.parent_id.as_deref() {
            None => true,
            Some("null") => parent.is_none(),
            Some(wanted) => parent == Some(wanted),
        }
    }
}

/// One provider page, retaining the provider's order and opaque cursors.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionPage {
    pub data: Vec<AgentSessionInfo>,
    pub cursor: SessionCursor,
}

/// Missing directions serialize as explicit nulls, not omitted fields.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCursor {
    pub next: Option<String>,
    pub previous: Option<String>,
}

/// `Session.Info.revert`: a staged rollback the user can still cancel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionRevertInfo {
    pub message_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub part_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<String>,
    /// `FileDiff.Info[]` verbatim, when the stage carried file changes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<serde_json::Value>,
}

/// Where a rollback stands, as `agent.revert.changed` reports it.
///
/// `staged` is a boundary the user can still cancel, `cleared` is that
/// cancellation -- redo -- and `committed` is the rollback applied, after
/// which the session has no staged revert at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RevertState {
    Staged,
    Committed,
    Cleared,
}

/// What happened to a project's worktrees, as `agent.worktree.changed`
/// reports it.
///
/// There is no `creating`: nothing in 2.0.1 announces a creation starting.
/// `POST /api/worktree` blocks until the worktree exists and then the
/// inventory changes, which is `updated`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeState {
    /// `worktree.updated`: the project's inventory changed -- something was
    /// created or removed. Re-list it.
    Updated,
    /// `worktree.resolved`: a location resolved to this worktree directory.
    Resolved,
    /// `worktree.ready` / `workspace.ready`.
    Ready,
    /// `worktree.failed` / `workspace.failed`; `error` carries the message.
    Failed,
}

/// `Session.Info.fork`: where a forked session was copied from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionForkInfo {
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub boundary_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
}

/// Observation and control ownership are independent of stored conversation history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRuntime {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<TranscriptSource>,
    pub source: RuntimeSource,
    pub interaction: RuntimeInteraction,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<TerminalRuntimeStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal: Option<RuntimeTerminal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<RuntimeReason>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptSource {
    Live,
    Persisted,
    Snapshot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeSource {
    Native,
    Terminal,
    Unobserved,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeInteraction {
    Native,
    Terminal,
    Unavailable,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeReason {
    NotLoaded,
    AmbiguousTerminal,
    TerminalUnavailable,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalRuntimeStatus {
    Idle,
    Working,
    Blocked,
    Starting,
    Completed,
    Unknown,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeTerminal {
    pub session_id: String,
    pub pane_id: String,
    /// Opaque observed terminal/conversation binding; compare only, never decode.
    /// It is not necessarily proof of a distinct process launch.
    pub instance_id: String,
}

impl SessionRuntime {
    pub fn apply(self, info: &mut AgentSessionInfo) {
        if self.source == RuntimeSource::Terminal {
            info.status = match self.status {
                Some(TerminalRuntimeStatus::Working | TerminalRuntimeStatus::Starting) => {
                    AgentSessionStatus::Busy
                }
                Some(TerminalRuntimeStatus::Idle) => AgentSessionStatus::Idle,
                _ => AgentSessionStatus::Unknown,
            };
        } else if self.source == RuntimeSource::Unobserved {
            info.status = AgentSessionStatus::Unknown;
        }
        info.runtime = Some(self);
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentSessionInfo {
    pub asid: AgentSessionId,
    /// The agent that owns this session: its `kind()`
    /// (`opencode`, `deepseek`). Stamped by the manager layer -- the session
    /// service and the mirror -- never by an adapter or a route. Empty only on
    /// a value that has not passed through one.
    #[serde(default)]
    pub agent_id: String,
    /// The agent's own id for this session.
    ///
    /// Omitted when it is the same string as `asid`, which on OpenCode it
    /// always is -- the gateway mints no ids of its own. It was 1.6 kB of
    /// every 21.5 kB list. A client that reads it should fall back to `asid`
    /// when it is absent, which is the rule that was already true in practice.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub backend_session_id: String,
    pub title: String,
    /// The mode (persona) the session runs in, such as OpenCode's `build`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelRef>,
    pub status: AgentSessionStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<SessionRuntime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_usage: Option<SessionContextUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_info: Option<SessionGitInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens: Option<TokensUsage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// `Session.Info.outcome`: `succeeded`, `failed` or `interrupted`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    /// The error behind a `failed` status, when one was reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<AgentErrorInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revert: Option<SessionRevertInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork: Option<SessionForkInfo>,
    /// `time.idle`: when the session last went idle. With `time_viewed`, this
    /// is the unread rule -- unread when `time_idle > time_viewed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_idle: Option<u64>,
    /// `time.viewed`: when the user last acknowledged the session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_viewed: Option<u64>,
    /// Set once OpenCode reports the session gone, so a client holding it open
    /// is told rather than left polling a 404.
    #[serde(default, skip_serializing_if = "is_false")]
    pub deleted: bool,
    pub updated_ms: u64,
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentProject {
    pub id: String,
    pub canonical: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vcs: Option<String>,
    #[serde(default)]
    pub sandboxes: Vec<String>,
    /// The project's directory is not on this host any more.
    ///
    /// OpenCode keeps a project entry for ever -- there is no remove or
    /// archive in its API -- so a throwaway checkout that has been deleted
    /// stays in the list and the app drew it as a workspace the user could
    /// open. Omitted while the directory is there, so an ordinary list is
    /// unchanged.
    #[serde(default, skip_serializing_if = "is_not_missing")]
    pub missing: bool,
}

fn is_not_missing(missing: &bool) -> bool {
    !*missing
}
