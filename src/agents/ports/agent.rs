use std::fmt;
use std::future::Future;
use std::pin::Pin;

use crate::agents::domain::{
    AgentCatalog, AgentProject, AgentSessionInfo, FormRequest, ModelRef, PermissionDecision,
    PermissionRequest, SessionPage, SessionQuery, TimelineItem,
};

pub type AgentFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, AgentError>> + Send + 'a>>;

/// A bounded tail whose pagination boundary is not yet accepted. Stateful
/// adapters provide a one-shot synchronous commit; dropping it discards the
/// candidate. The mirror must validate its revision before invoking this hook,
/// then accept the rows without another await. No rollback of shared state.
pub struct PreparedTimeline<'a> {
    pub items: Vec<TimelineItem>,
    pub(crate) commit: Option<TimelineCommit<'a>>,
}

#[derive(Default)]
pub(crate) struct HistoryCommit {
    /// Old accepted group to new accepted group, applied once to retained rows.
    pub order: std::collections::HashMap<String, String>,
    /// Candidate rows already carry the new projection, even if a position was reused.
    pub fresh_ids: std::collections::HashSet<String>,
    /// Canonical live groups whose provisional row identities are replaced.
    pub replace_groups: std::collections::HashSet<String>,
}

pub(crate) type TimelineCommit<'a> =
    Box<dyn FnOnce() -> Result<HistoryCommit, AgentError> + Send + 'a>;

impl PreparedTimeline<'_> {
    pub fn ready(items: Vec<TimelineItem>) -> Self {
        Self {
            items,
            commit: None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum AgentError {
    NotAvailable(String),
    SessionNotFound(String),
    /// A workspace directory the caller named is not on the host any more --
    /// a worktree removed, a throwaway repo deleted, an external drive
    /// unmounted. It carries the path, because the only useful thing to say
    /// about it is which folder went.
    ///
    /// Its own variant because it is the one agent failure that is not a
    /// fault: OpenCode answers a bare 500 for it, and relaying that as a 502
    /// told the user their agent was broken when their folder was simply
    /// gone.
    WorkspaceMissing(String),
    RequestFailed(String),
    Network(String),
    Protocol(String),
    Unsupported(String),
    /// The caller asked for something the gateway will not do on its behalf,
    /// such as handing the agent a file it never uploaded. A `400`, not an
    /// agent fault.
    InvalidRequest(String),
    /// A live external runtime must be controlled through its existing terminal.
    TerminalInteraction(Box<crate::agents::domain::SessionRuntime>),
    /// `load_earlier_timeline` has no cursor for the session -- no snapshot
    /// was read in this process, it was evicted, or the history changed
    /// under it. Not exhaustion: the app re-reads the snapshot and pages on.
    HistoryCursorLost,
    /// The inbox item is not queued: unknown, cancelled or already delivered.
    /// The App refetches the inbox.
    InboxItemNotFound(String),
    /// The session's last process ended on its own mid-turn, so a prompt is
    /// not sent until the App opens the conversation again (`/prepare`). A
    /// `409` the App answers by opening it, not an agent fault.
    OpenRequired(String),
}

impl fmt::Display for AgentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAvailable(msg) => write!(f, "Agent not available: {msg}"),
            Self::SessionNotFound(id) => write!(f, "Agent session not found: {id}"),
            Self::WorkspaceMissing(path) => {
                write!(f, "The workspace folder is gone: {path}")
            }
            Self::RequestFailed(msg) => write!(f, "Agent request failed: {msg}"),
            Self::Network(msg) => write!(f, "Network error communicating with the agent: {msg}"),
            Self::Protocol(msg) => write!(f, "Protocol error: {msg}"),
            Self::Unsupported(cap) => write!(f, "Agent does not support capability: {cap}"),
            Self::InvalidRequest(msg) => write!(f, "Invalid request: {msg}"),
            Self::HistoryCursorLost => f.write_str(
                "The earlier-history cursor for this session is gone; read the snapshot again",
            ),
            Self::InboxItemNotFound(msg) => write!(f, "Inbox item not found: {msg}"),
            Self::OpenRequired(msg) => f.write_str(msg),
            Self::TerminalInteraction(_) => write!(
                f,
                "Native interaction is unavailable; use the current terminal binding when provided"
            ),
        }
    }
}

impl std::error::Error for AgentError {}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FileDiffItem {
    pub path: String,
    pub patch: String,
    pub additions: usize,
    pub deletions: usize,
}

/// How a driver takes the files attached to a prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentMode {
    /// The agent's own API carries file parts.
    Native,
    /// Native file parts, restricted to files uploaded to this Gateway.
    /// Remote URLs, data URIs and arbitrary host paths are not accepted.
    NativeUploads,
    /// The agent has no attachment API but can read files off this host, so
    /// the prompt use case lists the paths in the text instead.
    ByPath,
}

/// A new service-owned session that an official terminal client can attach to.
/// No prompt has been submitted; the caller performs its existing one-shot delivery.
pub struct PreparedTerminalLaunch {
    pub session: AgentSessionInfo,
    pub arguments: Vec<String>,
}

/// Marker the gateway appends for agents that read host paths themselves.
pub const ATTACHED_FILES_MARKER: &str = "\n\nAttached files (on this host):";

/// `text` followed by a block listing `paths` for an agent that reads files
/// itself. Unchanged when there are no paths.
pub fn append_attachment_paths(text: &str, paths: &[String]) -> String {
    if paths.is_empty() {
        return text.to_string();
    }
    let mut out = format!("{text}{ATTACHED_FILES_MARKER}");
    for path in paths {
        out.push_str("\n- ");
        out.push_str(path);
    }
    out
}

/// Inverse of [`append_attachment_paths`]: prose for the reader, and the
/// host paths listed under the marker (for thumbs). Wire text stays as-is;
/// clients strip this only when painting a user row.
pub fn split_attachment_paths(text: &str) -> (&str, Vec<&str>) {
    let Some(at) = text.find(ATTACHED_FILES_MARKER) else {
        return (text, Vec::new());
    };
    let body = text[..at].trim_end();
    let paths = text[at + ATTACHED_FILES_MARKER.len()..]
        .lines()
        .filter_map(|line| {
            let path = line.strip_prefix("- ").unwrap_or(line).trim();
            (!path.is_empty()).then_some(path)
        })
        .collect();
    (body, paths)
}

/// Same rules as the App's `gatewayUploadName`: only UUID files under the
/// gateway uploads folder count as recovered attachments.
pub fn gateway_upload_name(path: &str) -> Option<&str> {
    let absolute = path.strip_prefix("file://").unwrap_or(path);
    if !absolute.starts_with('/')
        || absolute
            .bytes()
            .any(|b| matches!(b, b'\\' | b'%' | b'?' | b'#' | 0..=0x1f | 0x7f))
    {
        return None;
    }
    let name = absolute.rsplit('/').next()?;
    let (stem, ext) = name.rsplit_once('.')?;
    if ext.is_empty() || ext.len() > 10 || !ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    // 8-4-4-4-12 uuid
    let mut parts = stem.split('-');
    let expected = [8usize, 4, 4, 4, 12];
    for len in expected {
        let part = parts.next()?;
        if part.len() != len || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
    }
    if parts.next().is_some() {
        return None;
    }
    if !absolute.contains("/muqun-gateway/uploads/") {
        return None;
    }
    // Refuse nested folders (`…/uploads/cursor-store/…`); App only accepts the
    // direct uploads file.
    let after = absolute.split("/muqun-gateway/uploads/").nth(1)?;
    (after == name).then_some(name)
}

/// App `splitUploadedAttachmentSuffix`: recover ByPath handoff paths and the
/// prose above them. Fence-aware; only gateway upload UUID paths qualify.
pub fn split_uploaded_attachment_suffix(text: &str) -> (&str, Vec<&str>) {
    let Some(start) = text.rfind(ATTACHED_FILES_MARKER) else {
        return (text, Vec::new());
    };
    // Examples inside a code fence are prose, not a transport attachment envelope.
    let mut fence: Option<(char, usize)> = None;
    for line in text[..start].split('\n') {
        let indent = line.bytes().take_while(|b| *b == b' ').count().min(3);
        let body = &line[indent..];
        let marker = match body.as_bytes().first() {
            Some(b'`') => '`',
            Some(b'~') => '~',
            _ => continue,
        };
        let count = body.chars().take_while(|c| *c == marker).count();
        if count < 3 {
            continue;
        }
        let rest = &body[count..];
        match fence {
            None => fence = Some((marker, count)),
            Some((open, open_count))
                if marker == open && count >= open_count && rest.trim().is_empty() =>
            {
                fence = None;
            }
            _ => {}
        }
    }
    if fence.is_some() {
        return (text, Vec::new());
    }
    let mut lines = text[start + ATTACHED_FILES_MARKER.len()..]
        .trim_end_matches('\n')
        .split('\n');
    if lines.next() != Some("") {
        return (text, Vec::new());
    }
    let mut attachments = Vec::new();
    for line in lines {
        let Some(path) = line.strip_prefix("- ") else {
            return (text, Vec::new());
        };
        if gateway_upload_name(path).is_none() {
            return (text, Vec::new());
        }
        attachments.push(path);
    }
    if attachments.is_empty() {
        return (text, Vec::new());
    }
    (text[..start].trim_end(), attachments)
}

/// Drop Codex/Cursor-style `[Image #N]` labels that agents put in front of
/// the user's typed prose when photos were attached.
pub fn strip_image_labels(text: &str) -> &str {
    let mut rest = text.trim_start();
    while let Some(after) = rest.strip_prefix("[Image #") {
        let Some((number, suffix)) = after.split_once(']') else {
            break;
        };
        if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
            break;
        }
        rest = suffix.trim_start();
    }
    rest
}

/// Prose used to reconcile a live user echo with the Gateway's submitted
/// transcript: attachment path blocks and `[Image #N]` labels are ignored.
pub fn prompt_display_body(text: &str) -> &str {
    let (body, _) = split_attachment_paths(text);
    strip_image_labels(body).trim_end()
}

pub trait AgentPort: Send + Sync {
    /// Agent identifier (e.g. "opencode", "claude")
    fn kind(&self) -> &'static str;

    /// A bounded entry is safe only when older provider rows remain reachable.
    fn supports_earlier_timeline(&self) -> bool {
        false
    }

    /// Optional account rate windows, unrelated to context tokens or billing.
    fn account_limits(
        &self,
    ) -> AgentFuture<'_, crate::agents::domain::account_limits::AccountLimits> {
        Box::pin(async { Err(AgentError::Unsupported("account limits".into())) })
    }

    /// Drop any adapter-internal account-limits snapshot ahead of a forced refresh.
    fn invalidate_account_limits(&self) {}

    /// Cache key for manager-level account-limits caching. `None` disables
    /// serving a previously cached snapshot (for example while a live provider
    /// connection is down); changing the value invalidates cached snapshots.
    fn account_limits_cache_key(&self) -> Option<u64> {
        Some(0)
    }

    /// Whether transient rate-limit cooldown state should advertise `accountLimits`.
    fn has_active_account_limits(&self) -> bool {
        false
    }

    /// Latest context occupancy observed from an adapter's ordinary timeline
    /// reads without issuing an extra upstream roundtrip.
    fn observed_context_usage(
        &self,
        _session_id: &str,
    ) -> Option<crate::agents::domain::SessionContextUsage> {
        None
    }

    /// Health check / availability probe
    fn probe(&self) -> AgentFuture<'_, bool>;

    /// List known projects / workspaces
    fn list_projects(&self) -> AgentFuture<'_, Vec<AgentProject>>;

    /// List sessions, optionally filtered by directory, parent and search
    fn list_sessions<'a>(
        &'a self,
        query: &'a SessionQuery,
    ) -> AgentFuture<'a, Vec<AgentSessionInfo>>;

    /// Read one ordered page from a single provider, without losing cursors.
    fn list_sessions_page<'a>(&'a self, _query: &'a SessionQuery) -> AgentFuture<'a, SessionPage> {
        Box::pin(async { Err(AgentError::Unsupported("session pagination".into())) })
    }

    /// Create a new session
    fn create_session<'a>(
        &'a self,
        directory: Option<&'a str>,
        model: Option<&'a ModelRef>,
        mode: Option<&'a str>,
    ) -> AgentFuture<'a, AgentSessionInfo>;

    /// Create a new session with optional initial auto-approve enabled at launch
    /// so launch-scoped bypass agents avoid a spawn-then-respawn cycle.
    fn create_session_with_auto_approve<'a>(
        &'a self,
        directory: Option<&'a str>,
        model: Option<&'a ModelRef>,
        mode: Option<&'a str>,
        auto_approve: bool,
    ) -> AgentFuture<'a, AgentSessionInfo> {
        Box::pin(async move {
            let info = self.create_session(directory, model, mode).await?;
            if auto_approve {
                let _ = self.set_auto_approve(&info.asid.0, true).await;
            }
            Ok(info)
        })
    }

    /// Optionally pre-warm an agent runtime for `directory` (and `auto_approve`)
    /// so the next `create_session` starts immediately. No-op for persistent daemons.
    fn warm_session<'a>(
        &'a self,
        _directory: Option<&'a str>,
        _auto_approve: bool,
    ) -> AgentFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    /// Prepare a shared session from supported native CLI choices. Unsupported
    /// is returned only before creating a session; other failures are ambiguous
    /// and must never trigger a second launch or prompt delivery.
    fn prepare_terminal_launch<'a>(
        &'a self,
        _directory: &'a str,
        _title: &'a str,
        _arguments: &'a [String],
    ) -> AgentFuture<'a, PreparedTerminalLaunch> {
        Box::pin(async { Err(AgentError::Unsupported("shared terminal startup".into())) })
    }

    /// Get session metadata
    fn get_session<'a>(&'a self, session_id: &'a str) -> AgentFuture<'a, AgentSessionInfo>;

    /// Prepare a user-selected snapshot, even when its retained mirror is warm.
    /// Must not replace history or submit a prompt. Discovery and metadata-only
    /// reads do not call this hook. Rejected ownership must remain an error.
    fn prepare_selected_session<'a>(&'a self, _id: &'a str) -> AgentFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    /// Prepare a read-only snapshot or automatic resync. Adapters with dormant
    /// children override this hook so observing history cannot wake a process.
    /// The default preserves existing adapters' selection behavior.
    fn prepare_observed_session<'a>(&'a self, id: &'a str) -> AgentFuture<'a, ()> {
        self.prepare_selected_session(id)
    }

    /// Optional fresh runtime observation, without reading/replacing transcript history.
    fn session_runtime<'a>(
        &'a self,
        _id: &'a str,
    ) -> AgentFuture<'a, Option<crate::agents::domain::SessionRuntime>> {
        Box::pin(async { Ok(None) })
    }

    /// Whether `send_prompt` takes attachments natively or wants them listed
    /// in the text as host paths.
    fn attachment_mode(&self) -> AttachmentMode {
        AttachmentMode::Native
    }

    /// Submit a prompt to a session
    fn send_prompt<'a>(
        &'a self,
        session_id: &'a str,
        text: &'a str,
        attachments: &'a [String],
        delivery: Option<&'a str>,
    ) -> AgentFuture<'a, ()>;

    /// Gateway-authored presentation metadata, separate from model input.
    /// Providers without native message correlation preserve their existing echo.
    fn send_prompt_with_display<'a>(
        &'a self,
        session_id: &'a str,
        text: &'a str,
        _display_text: &'a str,
        attachments: &'a [String],
        delivery: Option<&'a str>,
    ) -> AgentFuture<'a, ()> {
        self.send_prompt(session_id, text, attachments, delivery)
    }

    /// Submit once and return the native message ID when the provider's receipt
    /// identifies the future user text row (ordinal zero) in its timeline.
    fn send_prompt_with_receipt<'a>(
        &'a self,
        session_id: &'a str,
        text: &'a str,
        display_text: &'a str,
        attachments: &'a [String],
        delivery: Option<&'a str>,
    ) -> AgentFuture<'a, Option<String>> {
        Box::pin(async move {
            self.send_prompt_with_display(session_id, text, display_text, attachments, delivery)
                .await?;
            Ok(None)
        })
    }

    /// Whether the agent's service takes an MCP server at runtime
    /// ([`AgentPort::add_mcp_server`]).
    fn adds_mcp_servers(&self) -> bool {
        false
    }

    /// Whether a session can be started with MCP servers of its own, which
    /// it keeps through loads and resumes and never trades for the agent's
    /// shared credential ([`AgentPort::create_scoped_session`]). Work from
    /// another computer runs only on such an agent.
    fn scoped_session_credentials(&self) -> bool {
        false
    }

    /// [`AgentPort::create_session_with_auto_approve`] with `mcp_servers`
    /// (ACP `mcpServers`) for this session alone, in place of the agent's own.
    fn create_scoped_session<'a>(
        &'a self,
        _directory: Option<&'a str>,
        _model: Option<&'a ModelRef>,
        _mode: Option<&'a str>,
        _auto_approve: bool,
        _mcp_servers: &'a serde_json::Value,
    ) -> AgentFuture<'a, AgentSessionInfo> {
        Box::pin(async {
            Err(AgentError::Unsupported(
                "per-session MCP credentials".into(),
            ))
        })
    }

    /// Check the selected thread's catalog, not only the provider's global catalog.
    fn session_mcp_connected<'a>(
        &'a self,
        _asid: &'a str,
        directory: Option<&'a str>,
    ) -> AgentFuture<'a, bool> {
        self.mcp_server_connected("muqun", directory)
    }

    fn refresh_session_mcp<'a>(&'a self, _asid: &'a str) -> AgentFuture<'a, bool> {
        Box::pin(async { Ok(false) })
    }

    /// Whether the MCP server `name` is connected for `directory`.
    fn mcp_server_connected<'a>(
        &'a self,
        _name: &'a str,
        _directory: Option<&'a str>,
    ) -> AgentFuture<'a, bool> {
        Box::pin(async { Ok(false) })
    }

    /// Register (or replace) the MCP server `name` with `config` for
    /// `directory`. OpenCode keeps runtime configuration; Codex registers one
    /// missing host entry with a version fence and preserves existing entries.
    fn add_mcp_server<'a>(
        &'a self,
        _name: &'a str,
        _config: &'a serde_json::Value,
        _directory: Option<&'a str>,
    ) -> AgentFuture<'a, ()> {
        Box::pin(async {
            Err(AgentError::InvalidRequest(
                "this agent takes no MCP server at runtime".into(),
            ))
        })
    }

    /// Whether a task's session of this agent takes the task sentence
    /// through [`AgentPort::set_session_instruction`]; by default the agents
    /// whose service takes MCP servers at runtime.
    fn takes_session_instructions(&self) -> bool {
        self.adds_mcp_servers()
    }

    /// Whether a task's session of this agent has no instruction channel its
    /// model reads (no system prompt, MCP server instructions ignored), so
    /// the task sentence goes at the end of the task's first prompt instead;
    /// the served transcript cuts it (`tasks::transcript`).
    fn task_sentence_in_prompt(&self) -> bool {
        false
    }

    /// Attach (or replace) a durable instruction `text` under `key` to
    /// session `session_id`, outside its conversation. `Ok(false)` when the
    /// agent has no such thing.
    fn set_session_instruction<'a>(
        &'a self,
        _session_id: &'a str,
        _key: &'a str,
        _text: &'a str,
    ) -> AgentFuture<'a, bool> {
        Box::pin(async { Ok(false) })
    }

    /// Remove the instruction under `key` from session `session_id`.
    fn remove_session_instruction<'a>(
        &'a self,
        _session_id: &'a str,
        _key: &'a str,
    ) -> AgentFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    /// Revert session to a previous message and roll back file changes
    fn revert_session<'a>(
        &'a self,
        session_id: &'a str,
        message_id: &'a str,
    ) -> AgentFuture<'a, ()>;

    /// Interrupt current session execution
    fn interrupt<'a>(&'a self, session_id: &'a str) -> AgentFuture<'a, ()>;

    /// Switch session active model
    fn switch_model<'a>(&'a self, session_id: &'a str, model: &'a ModelRef) -> AgentFuture<'a, ()>;

    /// Switch session active agent mode
    fn switch_mode<'a>(&'a self, session_id: &'a str, mode: &'a str) -> AgentFuture<'a, ()>;

    /// Set the agent's own permission bypass for this session. Disabling
    /// returns its native selector to off, or restores its previous mode.
    /// Only an agent whose bypass is a session-scoped control implements this
    /// (`crate::agents::auto_approve`); the rest answer `Unsupported`.
    fn set_auto_approve<'a>(&'a self, _session_id: &'a str, _enabled: bool) -> AgentFuture<'a, ()> {
        Box::pin(async { Err(AgentError::Unsupported("session auto-approve".into())) })
    }

    /// Whether the session runs in the agent's own bypass mode right now,
    /// read from the agent; `None` where that control does not exist.
    fn auto_approve<'a>(&'a self, _session_id: &'a str) -> AgentFuture<'a, Option<bool>> {
        Box::pin(async { Ok(None) })
    }

    /// Search files in workspace, optionally scoped to a directory
    fn find_files<'a>(
        &'a self,
        query: &'a str,
        limit: usize,
        directory: Option<&'a str>,
    ) -> AgentFuture<'a, Vec<serde_json::Value>>;

    /// Reply to a permission request, optionally with a rejection reason
    fn reply_permission<'a>(
        &'a self,
        session_id: &'a str,
        request_id: &'a str,
        decision: PermissionDecision,
        message: Option<&'a str>,
    ) -> AgentFuture<'a, ()>;

    /// Reply to an interactive form
    fn reply_form<'a>(
        &'a self,
        session_id: &'a str,
        form_id: &'a str,
        answers: serde_json::Value,
    ) -> AgentFuture<'a, ()>;

    /// Fetch available catalog (models, agents, MCP)
    fn get_catalog<'a>(&'a self, directory: Option<&'a str>) -> AgentFuture<'a, AgentCatalog>;

    /// Providers whose plugins are session-scoped must use the exact native
    /// session, never infer its preset from a shared working directory.
    fn get_catalog_for_session<'a>(
        &'a self,
        _session_id: Option<&'a str>,
        directory: Option<&'a str>,
    ) -> AgentFuture<'a, AgentCatalog> {
        self.get_catalog(directory)
    }

    /// Whether the latest catalog read actually received a skills list.
    /// Stays false when the host has no skills method or the call failed.
    fn skills_listed(&self) -> bool {
        false
    }

    /// Whether the latest catalog read included slash commands from the
    /// downloaded command catalog. Stays false when that file is absent.
    fn slash_commands_listed(&self) -> bool {
        false
    }

    /// When opening a session last failed because the agent is not signed in
    /// on this host (Unix ms). `None` until that happens, and again once a
    /// later open succeeds or the owner asks to check again.
    fn signin_failure(&self) -> Option<u64> {
        None
    }

    /// Forget a remembered sign-in failure, so the next open asks the agent.
    fn forget_signin_failure(&self) {}

    /// Fetch the VCS diff for a session's directory. `mode` is one of
    /// `working`, `branch` or `committed`; OpenCode requires it.
    fn get_vcs_diff<'a>(
        &'a self,
        session_id: &'a str,
        mode: &'a str,
    ) -> AgentFuture<'a, Vec<FileDiffItem>>;

    /// Permission requests still pending for a session. Used to catch up on
    /// anything raised while the event stream was down -- `/api/event` is
    /// volatile by contract and events during a disconnect are lost.
    fn get_pending_permissions<'a>(
        &'a self,
        session_id: &'a str,
    ) -> AgentFuture<'a, Vec<PermissionRequest>>;

    /// Forms still pending for a session, for the same reason.
    fn get_pending_forms<'a>(&'a self, session_id: &'a str) -> AgentFuture<'a, Vec<FormRequest>>;

    /// Fetch historical timeline items for a session
    fn get_timeline<'a>(
        &'a self,
        session_id: &'a str,
        limit: usize,
    ) -> AgentFuture<'a, Vec<TimelineItem>>;

    /// Prepare a canonical snapshot tail. Legacy/stateless adapters keep their
    /// existing reads; stateful pagination is committed at mirror acceptance.
    fn prepare_timeline<'a>(
        &'a self,
        session_id: &'a str,
        limit: usize,
    ) -> AgentFuture<'a, PreparedTimeline<'a>> {
        Box::pin(async move {
            self.get_timeline(session_id, limit)
                .await
                .map(PreparedTimeline::ready)
        })
    }

    /// Read evidence for an MCP caller without publishing App pagination.
    /// None means the provider authoritatively reports no active turn; stale
    /// mirror tool rows must not override that answer. Errors remain errors.
    fn mcp_call_timeline<'a>(
        &'a self,
        session_id: &'a str,
        limit: usize,
    ) -> AgentFuture<'a, Option<Vec<TimelineItem>>> {
        Box::pin(async move {
            self.prepare_timeline(session_id, limit)
                .await
                .map(|prepared| Some(prepared.items))
        })
    }

    /// The next older page after `get_timeline`, or an empty page when this
    /// supporting agent has no further history. Unsupported adapters must not
    /// present an empty page as successful exhaustion. The newest page stays
    /// the snapshot.
    fn load_earlier_timeline<'a>(
        &'a self,
        _session_id: &'a str,
        _limit: usize,
    ) -> AgentFuture<'a, Vec<TimelineItem>> {
        Box::pin(async { Err(AgentError::Unsupported("timeline earlier".into())) })
    }

    /// Prepare an older page without consuming stateful pagination. The
    /// session service accepts it under the same mirror boundary as its rows.
    fn prepare_earlier_timeline<'a>(
        &'a self,
        session_id: &'a str,
        limit: usize,
    ) -> AgentFuture<'a, PreparedTimeline<'a>> {
        Box::pin(async move {
            self.load_earlier_timeline(session_id, limit)
                .await
                .map(PreparedTimeline::ready)
        })
    }

    /// Delete a session
    fn delete_session<'a>(&'a self, _session_id: &'a str) -> AgentFuture<'a, ()> {
        Box::pin(async { Err(AgentError::Unsupported("delete_session".into())) })
    }

    /// Rename a session
    fn rename_session<'a>(&'a self, _session_id: &'a str, _title: &'a str) -> AgentFuture<'a, ()> {
        Box::pin(async { Err(AgentError::Unsupported("rename_session".into())) })
    }

    /// Fork a session
    fn fork_session<'a>(
        &'a self,
        _session_id: &'a str,
        _message_id: Option<&'a str>,
    ) -> AgentFuture<'a, AgentSessionInfo> {
        Box::pin(async { Err(AgentError::Unsupported("fork_session".into())) })
    }

    /// Fast read-only preview of recent timeline items directly from local
    /// storage without starting or waking the agent process.
    fn preview_timeline<'a>(
        &'a self,
        _session_id: &'a str,
        _limit: usize,
    ) -> AgentFuture<'a, Option<Vec<TimelineItem>>> {
        Box::pin(async { Ok(None) })
    }

    /// Clear a staged revert
    fn clear_revert<'a>(&'a self, _session_id: &'a str) -> AgentFuture<'a, ()> {
        Box::pin(async { Err(AgentError::Unsupported("clear_revert".into())) })
    }

    /// Stage revert to message_id
    fn stage_revert<'a>(
        &'a self,
        _session_id: &'a str,
        _message_id: &'a str,
        _files: Option<bool>,
    ) -> AgentFuture<'a, serde_json::Value> {
        Box::pin(async { Err(AgentError::Unsupported("stage_revert".into())) })
    }

    /// Commit revert
    fn commit_revert<'a>(&'a self, _session_id: &'a str) -> AgentFuture<'a, ()> {
        Box::pin(async { Err(AgentError::Unsupported("commit_revert".into())) })
    }

    /// Move session to a new directory
    fn move_session<'a>(
        &'a self,
        _session_id: &'a str,
        _directory: &'a str,
    ) -> AgentFuture<'a, ()> {
        Box::pin(async { Err(AgentError::Unsupported("move_session".into())) })
    }

    /// Compact a session's history
    fn compact_session<'a>(
        &'a self,
        _session_id: &'a str,
        _delivery: Option<&'a str>,
    ) -> AgentFuture<'a, serde_json::Value> {
        Box::pin(async { Err(AgentError::Unsupported("compact_session".into())) })
    }

    /// Get session context
    fn get_context<'a>(&'a self, _session_id: &'a str) -> AgentFuture<'a, Vec<serde_json::Value>> {
        Box::pin(async { Err(AgentError::Unsupported("get_context".into())) })
    }

    /// Mark session as backgrounded
    fn background_session<'a>(&'a self, _session_id: &'a str) -> AgentFuture<'a, ()> {
        Box::pin(async { Err(AgentError::Unsupported("background_session".into())) })
    }

    /// Wait for session idle
    fn wait_session<'a>(&'a self, _session_id: &'a str) -> AgentFuture<'a, ()> {
        Box::pin(async { Err(AgentError::Unsupported("wait_session".into())) })
    }

    /// Mark session as viewed
    fn view_session<'a>(&'a self, _session_id: &'a str, _idle: u64) -> AgentFuture<'a, ()> {
        Box::pin(async { Err(AgentError::Unsupported("view_session".into())) })
    }

    /// Export session transcript
    fn export_session<'a>(
        &'a self,
        _session_id: &'a str,
        _sanitize: Option<bool>,
    ) -> AgentFuture<'a, serde_json::Value> {
        Box::pin(async { Err(AgentError::Unsupported("export_session".into())) })
    }

    /// Run a slash command in session
    fn execute_command<'a>(
        &'a self,
        session_id: &'a str,
        name: &'a str,
        arguments: &'a str,
        delivery: Option<&'a str>,
    ) -> AgentFuture<'a, serde_json::Value> {
        Box::pin(async move {
            self.run_command(session_id, name, arguments, delivery)
                .await?;
            Ok(serde_json::json!({"submitted":true}))
        })
    }

    fn run_command<'a>(
        &'a self,
        _session_id: &'a str,
        _name: &'a str,
        _arguments: &'a str,
        _delivery: Option<&'a str>,
    ) -> AgentFuture<'a, ()> {
        Box::pin(async { Err(AgentError::Unsupported("run_command".into())) })
    }

    /// Worktree operations
    fn list_worktrees<'a>(
        &'a self,
        _directory: Option<&'a str>,
    ) -> AgentFuture<'a, Vec<serde_json::Value>> {
        Box::pin(async { Err(AgentError::Unsupported("list_worktrees".into())) })
    }

    fn create_worktree<'a>(
        &'a self,
        _directory: Option<&'a str>,
        _input: &'a serde_json::Value,
    ) -> AgentFuture<'a, serde_json::Value> {
        Box::pin(async { Err(AgentError::Unsupported("create_worktree".into())) })
    }

    fn remove_worktree<'a>(
        &'a self,
        _directory: Option<&'a str>,
        _worktree: &'a str,
        _force: Option<bool>,
    ) -> AgentFuture<'a, ()> {
        Box::pin(async { Err(AgentError::Unsupported("remove_worktree".into())) })
    }

    fn refresh_worktrees<'a>(&'a self, _directory: Option<&'a str>) -> AgentFuture<'a, ()> {
        Box::pin(async { Err(AgentError::Unsupported("refresh_worktrees".into())) })
    }

    /// Skill operations
    fn get_skills<'a>(
        &'a self,
        _directory: Option<&'a str>,
    ) -> AgentFuture<'a, Vec<serde_json::Value>> {
        Box::pin(async { Err(AgentError::Unsupported("get_skills".into())) })
    }

    fn activate_skill<'a>(
        &'a self,
        _session_id: &'a str,
        _name: &'a str,
        _resume: Option<bool>,
    ) -> AgentFuture<'a, ()> {
        Box::pin(async { Err(AgentError::Unsupported("activate_skill".into())) })
    }

    /// Shell operations
    fn list_shells<'a>(
        &'a self,
        _directory: Option<&'a str>,
    ) -> AgentFuture<'a, Vec<serde_json::Value>> {
        Box::pin(async { Err(AgentError::Unsupported("list_shells".into())) })
    }

    fn get_shell<'a>(&'a self, _shell_id: &'a str) -> AgentFuture<'a, serde_json::Value> {
        Box::pin(async { Err(AgentError::Unsupported("get_shell".into())) })
    }

    fn get_shell_output<'a>(
        &'a self,
        _shell_id: &'a str,
        _cursor: Option<u64>,
        _limit: Option<usize>,
    ) -> AgentFuture<'a, serde_json::Value> {
        Box::pin(async { Err(AgentError::Unsupported("get_shell_output".into())) })
    }

    fn kill_shell<'a>(&'a self, _shell_id: &'a str) -> AgentFuture<'a, serde_json::Value> {
        Box::pin(async { Err(AgentError::Unsupported("kill_shell".into())) })
    }

    /// Inbox operations
    fn edit_inbox_item<'a>(
        &'a self,
        _session_id: &'a str,
        _inbox_id: &'a str,
        _text: &'a str,
    ) -> AgentFuture<'a, ()> {
        Box::pin(async { Err(AgentError::Unsupported("edit_inbox_item".into())) })
    }

    fn get_inbox<'a>(&'a self, _session_id: &'a str) -> AgentFuture<'a, Vec<serde_json::Value>> {
        Box::pin(async { Err(AgentError::Unsupported("get_inbox".into())) })
    }

    fn cancel_inbox_item<'a>(
        &'a self,
        _session_id: &'a str,
        _inbox_id: &'a str,
    ) -> AgentFuture<'a, ()> {
        Box::pin(async { Err(AgentError::Unsupported("cancel_inbox_item".into())) })
    }

    fn set_inbox_delivery<'a>(
        &'a self,
        _session_id: &'a str,
        _inbox_id: &'a str,
        _delivery: &'a str,
    ) -> AgentFuture<'a, ()> {
        Box::pin(async { Err(AgentError::Unsupported("set_inbox_delivery".into())) })
    }

    /// Saved permissions operations
    fn list_saved_permissions<'a>(
        &'a self,
        _project_id: Option<&'a str>,
    ) -> AgentFuture<'a, Vec<serde_json::Value>> {
        Box::pin(async { Err(AgentError::Unsupported("list_saved_permissions".into())) })
    }

    fn delete_saved_permission<'a>(&'a self, _id: &'a str) -> AgentFuture<'a, ()> {
        Box::pin(async { Err(AgentError::Unsupported("delete_saved_permission".into())) })
    }
}

#[cfg(test)]
mod uploaded_suffix_tests {
    use super::*;

    #[test]
    fn gateway_upload_name_matches_the_app() {
        let ok =
            "/home/ryu/.local/share/muqun-gateway/uploads/fc263af9-df7b-4438-a079-861883eee43f.jpg";
        assert_eq!(
            gateway_upload_name(ok),
            Some("fc263af9-df7b-4438-a079-861883eee43f.jpg")
        );
        assert!(gateway_upload_name(
            "/home/ryu/.local/share/muqun-gateway/uploads/cursor-store/s/a.jpg"
        )
        .is_none());
        assert!(gateway_upload_name("/tmp/photo.jpg").is_none());
    }

    #[test]
    fn split_uploaded_attachment_suffix_matches_the_app() {
        let path =
            "/home/ryu/.local/share/muqun-gateway/uploads/fc263af9-df7b-4438-a079-861883eee43f.jpg";
        let text = format!("look{ATTACHED_FILES_MARKER}\n- {path}");
        let (body, attachments) = split_uploaded_attachment_suffix(&text);
        assert_eq!(body, "look");
        assert_eq!(attachments, vec![path]);
        let fenced = format!("```\n{ATTACHED_FILES_MARKER}\n- {path}\n```");
        assert!(split_uploaded_attachment_suffix(&fenced).1.is_empty());
    }
}
