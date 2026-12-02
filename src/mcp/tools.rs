//! The MCP tool surface: thin adapters over `FleetService` and `TaskService`.
//! Every result is one JSON text block of at most [`MAX_RESULT_BYTES`];
//! long work returns a handle that `tasks.wait` polls.

use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, CancelTaskParams, ContentBlock, DetailedTask, GetSkillRequestParams,
    GetSkillResult, GetTaskParams, GetTaskResult, Implementation, JsonObject, ListResourcesResult,
    ListSkillsResult, PaginatedRequestParams, ReadResourceDirectoryRequestParams,
    ReadResourceDirectoryResult, ReadResourceRequestParams, ReadResourceResponse,
    ServerCapabilities, ServerConfig, Task as McpTask, TaskPayload, TaskStatus,
};
use rmcp::schemars::{self, JsonSchema};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{tool, tool_handler, tool_router, ErrorData, ServerHandler};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::lineage;
use super::tokens::AssistantSession;
use crate::fleet::manifest::{is_self, DescribeError};
use crate::tasks::domain::{clip, TaskBinding, TaskId, TaskPrincipal, REPORTED_STATES};
use crate::tasks::run_command::{RunHandle, RunRequest};
use crate::tasks::service::{
    summary_line, task_directory, valid_goal, valid_name, DelegateRequest, Outcome, ReadWhat,
    TaskError,
};
use crate::AppState;

pub(crate) const MAX_RESULT_BYTES: usize = 16 * 1024;
pub(crate) const MAX_WAIT_S: u64 = 45;
pub(crate) const DEFAULT_WAIT_S: u64 = 30;
const MAX_COMMAND_BYTES: usize = 16 * 1024;
/// Room left for `"truncated":true` when a result is clipped.
const CLIP_BUDGET: usize = MAX_RESULT_BYTES - 32;

pub(crate) fn wait_slice(timeout_s: Option<u64>) -> Duration {
    Duration::from_secs(timeout_s.unwrap_or(DEFAULT_WAIT_S).clamp(1, MAX_WAIT_S))
}

/// A JSON tool result. One too large is cut down by [`fit`] and says
/// `"truncated": true`.
pub(crate) fn ok(mut value: Value) -> CallToolResult {
    if fit(&mut value) {
        if let Some(fields) = value.as_object_mut() {
            fields.insert("truncated".into(), Value::Bool(true));
        }
    }
    let text = value.to_string();
    if text.len() > MAX_RESULT_BYTES {
        tracing::warn!("an MCP result of {} bytes did not fit", text.len());
        return fail("internal", "The call failed.");
    }
    CallToolResult::success(vec![ContentBlock::text(text)])
}

/// An error result: `{error: <code>, message}`.
pub(crate) fn fail(code: &str, message: &str) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(
        json!({ "error": code, "message": message }).to_string(),
    )])
}

/// Bring `value` within [`CLIP_BUDGET`] bytes of JSON: first drop tail items
/// of its largest array (keeping one), then clip its longest strings,
/// keeping their ends. Each step is one linear pass over the value, never a
/// re-serialisation per cut. Whether anything was cut.
fn fit(value: &mut Value) -> bool {
    let mut index = Index::default();
    let size = index.measure(value, &mut String::new());
    let mut excess = size.saturating_sub(CLIP_BUDGET);
    if excess == 0 {
        return false;
    }
    let largest = index.arrays.iter().max_by_key(|(_, len)| *len);
    if let Some(Value::Array(items)) = largest.and_then(|(at, _)| value.pointer_mut(at)) {
        while excess > 0 && items.len() > 1 {
            let dropped = items.pop().expect("more than one item");
            // The item and the comma before it.
            excess = excess.saturating_sub(dropped.to_string().len() + 1);
        }
    }
    if excess == 0 {
        return true;
    }
    let mut index = Index::default();
    index.measure(value, &mut String::new());
    // Longest first; of equally long strings, the first in the document.
    index
        .strings
        .sort_by_key(|(_, len)| std::cmp::Reverse(*len));
    for (at, len) in index.strings {
        let Some(Value::String(text)) = value.pointer_mut(&at) else {
            continue;
        };
        if excess == 0 || text.len() <= "…".len() {
            break;
        }
        let clipped = clip(text, text.len().saturating_sub(excess + "…".len()));
        excess = excess.saturating_sub(len.saturating_sub(json_len(&clipped)));
        *text = clipped;
    }
    true
}

/// The serialised length of a JSON string holding `text`.
fn json_len(text: &str) -> usize {
    serde_json::to_string(text).map_or(text.len() + 2, |json| json.len())
}

/// Where a value's arrays and strings are (JSON pointers) and how many bytes
/// of JSON each takes.
#[derive(Default)]
struct Index {
    arrays: Vec<(String, usize)>,
    strings: Vec<(String, usize)>,
}

impl Index {
    /// The serialised length of `value` (at pointer `at`), recording its
    /// arrays and strings on the way.
    fn measure(&mut self, value: &Value, at: &mut String) -> usize {
        let nested = |index: &mut Self, at: &mut String, step: &str, item: &Value| {
            let parent = at.len();
            at.push('/');
            at.push_str(&step.replace('~', "~0").replace('/', "~1"));
            let len = index.measure(item, at);
            at.truncate(parent);
            len
        };
        match value {
            Value::String(text) => {
                let len = json_len(text);
                self.strings.push((at.clone(), len));
                len
            }
            Value::Array(items) => {
                let mut len = 2 + items.len().saturating_sub(1);
                for (i, item) in items.iter().enumerate() {
                    len += nested(self, at, &i.to_string(), item);
                }
                self.arrays.push((at.clone(), len));
                len
            }
            Value::Object(fields) => {
                let mut len = 2 + fields.len().saturating_sub(1);
                for (key, item) in fields {
                    len += json_len(key) + 1 + nested(self, at, key, item);
                }
                len
            }
            scalar => scalar.to_string().len(),
        }
    }
}

fn invalid(message: &str) -> CallToolResult {
    fail("invalid_arguments", message)
}

/// Generic answers; the details go to the log.
fn task_error(error: TaskError) -> CallToolResult {
    match error {
        // Someone else's task is not found either, so ids cannot be probed.
        TaskError::NotFound | TaskError::NotYours => {
            fail("task_not_found", "No task with that task_id.")
        }
        TaskError::UnknownMachine { known, .. } => {
            let known: Vec<String> = std::iter::once("self".to_owned()).chain(known).collect();
            fail(
                "machine_unknown",
                &format!("Unknown machine. Known: {}.", known.join(", ")),
            )
        }
        TaskError::MachineUnreachable(name) => fail(
            "machine_unreachable",
            &format!("{name} has not answered in the last 2 minutes; nothing was started there."),
        ),
        TaskError::DelegationsDisabled(name) => fail(
            "delegations_disabled",
            &format!("{name} does not take work from other computers (its owner switched it off)."),
        ),
        TaskError::DelegationLoop(name) => fail(
            "delegation_loop",
            &format!(
                "Your task was handed to this computer by another one, so it cannot hand work on to {name}: one hop only. Do it here, or finish with tasks.complete (outcome blocked) and say what needs {name}."
            ),
        ),
        TaskError::DelegationScopeUnsupported => fail(
            "delegation_scope_unsupported",
            "This agent gives all its sessions one shared tool credential, so it cannot take work from another computer. Nothing was started.",
        ),
        TaskError::FeatureUnsupported(why) => fail("feature_unsupported", &why),
        // A linked computer said the agent there cannot take this
        // computer's work (or it runs a gateway that cannot at all).
        TaskError::PeerRefused { machine, code } if code == "delegation_scope_unsupported" => fail(
            &code,
            &format!(
                "{machine} cannot run that agent for another computer: its sessions share one tool credential there, or {machine} runs a gateway too old to isolate one. Nothing was started. Name an agent that gives each session its own credential (claude, cursor, antigravity, copilot, qoder, fx), or leave agent_id out."
            ),
        ),
        TaskError::LineageUnresolved => fail(
            "lineage_unresolved",
            "The calling session or its task ancestry could not be resolved. Nothing was forwarded. Continue locally or ask the user to start the work from their own session.",
        ),
        TaskError::PeerUnauthorized(name) => fail(
            "unauthorized",
            &format!(
                "{name} no longer accepts this computer; link again from your phone."
            ),
        ),
        // An argument the computer there refused is the same mistake as here.
        TaskError::PeerRefused { machine, code }
            if matches!(
                code.as_str(),
                "invalid_request" | "unknown_model" | "unknown_variant" | "terminal_unknown"
            ) =>
        {
            invalid(&format!("{machine} refused the arguments ({code})."))
        }
        // The code is the peer's own, already bounded to `[a-z0-9_]{1,64}`.
        TaskError::PeerRefused { machine, code } => {
            fail(&code, &format!("{machine} refused the task ({code})."))
        }
        TaskError::AgentUnavailable(_) => fail(
            "agent_unavailable",
            "That agent is not available on this computer.",
        ),
        TaskError::PaneAgentsUnsupported(agent) => fail(
            "feature_unsupported",
            &format!(
                "'{agent}' cannot take tasks here: this computer cannot run it as an agent \
                 session. Delegate to an agent fleet.describe lists, such as claude or codex."
            ),
        ),
        TaskError::UnknownModel(_) => invalid(
            "Unknown model for that agent. Use a model id from its catalog, or <provider_id>/<model_id>.",
        ),
        TaskError::UnknownVariant { wanted, offered } => invalid(
            &crate::tasks::service::unknown_variant_message(Default::default(), &wanted, &offered),
        ),
        TaskError::NoTimeline => invalid("Only a delegated task has a timeline."),
        TaskError::InvalidSummary => invalid("summary must be non-empty and at most 32 KiB"),
        TaskError::InvalidRequest(why) => invalid(&why),
        TaskError::ChildrenOpen(which) => fail("children_open", &which),
        TaskError::NoTerminal => fail(
            "no_terminal",
            "No terminal session is reachable on this computer.",
        ),
        TaskError::TerminalUnknown(id) => invalid(&format!(
            "No terminal session '{id}' on this computer; leave terminal out to use the first that answers."
        )),
        error => {
            tracing::warn!("MCP task call failed: {error}");
            fail("internal", "The call failed.")
        }
    }
}

/// What a session started for another computer's task is told: its own
/// task and how to end it, since nothing else is open to it.
const TASK_SESSION_INSTRUCTIONS: &str = "Muqun Gateway on this computer. This session was \
     started for one Muqun task that another computer sent: tasks.read without a task_id \
     shows it. When the whole task is finished, call tasks.complete with a one-line summary; \
     when blocked on the user, call it with outcome \"blocked\" and the reason (fallback: end \
     with MUQUN_TASK_DONE: <summary> or MUQUN_TASK_BLOCKED: <reason>). This session cannot \
     start commands or tasks through Muqun, here or on another computer; do the work with \
     your own tools.";

/// The reminder a delegating agent reads with its child's result.
pub(crate) const CHILD_REMINDER: &str =
    "If this result finishes your own task, call tasks.complete with a one-line summary.";

/// `answer` about `child` (a `tasks.read` or `tasks.wait`) with
/// [`CHILD_REMINDER`] as `when_finished`, when the child has a result and was
/// delegated by a task still open. The line typed into a parent's pane stays
/// plain prose; the reminder rides on what the agent reads.
pub(crate) async fn with_reminder(state: &AppState, mut answer: Value, child: &TaskId) -> Value {
    let Ok(Some(task)) = state.tasks.task(child).await else {
        return answer;
    };
    let (source, machine) = match &task.binding {
        TaskBinding::Peer {
            peer_server_id,
            peer_name,
            ..
        } => (peer_server_id.as_str(), peer_name.as_str()),
        _ => (state.config.server_id.as_str(), state.config.label.as_str()),
    };
    super::files::attach_output(
        &mut answer,
        source,
        machine,
        source == state.config.server_id,
    );
    if !REPORTED_STATES.contains(&task.state) {
        return answer;
    }
    let Some(parent) = task.parent.as_ref() else {
        return answer;
    };
    if let Ok(Some(parent)) = state.tasks.task(parent).await {
        if !parent.state.is_terminal() && answer.is_object() {
            answer["when_finished"] = json!(CHILD_REMINDER);
        }
    }
    answer
}

fn reply<T: Serialize>(result: Result<T, TaskError>) -> Result<CallToolResult, ErrorData> {
    Ok(match result {
        Ok(value) => ok(json!(value)),
        Err(error) => task_error(error),
    })
}

/// What `exec.run` answers: the handle, redacted/reduced output, and the pane.
fn command_result(handle: RunHandle) -> Value {
    let pane = match &handle.task.binding {
        TaskBinding::Pane {
            session_id,
            pane_id,
            ..
        } => json!({ "session_id": session_id, "pane_id": pane_id }),
        _ => Value::Null,
    };
    let reduced =
        super::reducer::reduce_command_output(&handle.stdout_tail, handle.exit_code, 10 * 1024);
    let mut out = json!({
        "task_id": handle.task.id.0,
        "state": handle.task.state,
        "exit_code": handle.exit_code,
        "stdout_tail": reduced.stdout_tail,
        "duration_ms": handle.duration_ms,
        "pane": pane,
    });
    if let Some(name) = &handle.task.label {
        out["name"] = json!(name);
        out["ready"] = json!(handle.ready);
    }
    if !reduced.key_errors.is_empty() {
        out["key_errors"] = json!(reduced.key_errors);
    }
    if reduced.omitted_lines > 0 {
        out["omitted_lines"] = json!(reduced.omitted_lines);
        out["original_bytes"] = json!(reduced.original_bytes);
    }
    if reduced.redacted {
        out["redacted"] = json!(true);
    }
    out
}

fn sanitize_waited(waited: &mut crate::tasks::service::Waited) -> Vec<String> {
    let mut key_errors = Vec::new();
    if let Some(ref mut tail) = waited.stdout_tail {
        let reduced = super::reducer::reduce_command_output(tail, waited.task.exit_code, 8 * 1024);
        *tail = reduced.stdout_tail;
        key_errors.extend(reduced.key_errors);
    }
    if let Some(ref mut answer) = waited.answer {
        let (clean, _) = super::reducer::redact_secrets(answer);
        if key_errors.is_empty() {
            key_errors.extend(super::reducer::extract_key_errors(&clean, 6));
        }
        *answer = clean;
    }
    if let Some(ref mut summary) = waited.task.summary {
        let (clean, _) = super::reducer::redact_secrets(summary);
        *summary = clean;
    }
    key_errors
}

/// An absolute, existing directory, canonicalized.
fn directory(cwd: &str) -> Result<PathBuf, CallToolResult> {
    task_directory(cwd).map_err(|_| invalid("cwd must be an existing absolute directory"))
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct DescribeArgs {
    /// The computer to describe: "self" (default), or a linked computer's name (from `peers`) or machineId (from fleet.list).
    #[serde(default)]
    pub machine: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct PresentFileArgs {
    /// Exact regular file inside the computer's home (absolute or ~/). Hidden paths and symlinks are refused. Maximum 25 MiB.
    pub path: String,
    /// This computer (self), or a linked computer name or ID.
    pub machine: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct TransferFileArgs {
    /// Transfer direction: "push" (this computer -> machine) or "pull" (machine -> this computer).
    pub direction: String,
    /// Linked computer name or ID (from fleet.describe).
    pub machine: String,
    /// Path on this computer (absolute or ~/).
    pub local_path: String,
    /// Path on the linked computer (absolute or ~/).
    pub remote_path: String,
    /// Replace an existing destination file (default false; refuses with already_exists otherwise).
    #[serde(default)]
    pub overwrite: Option<bool>,
    /// Resume from an existing partial transfer if present (default true).
    #[serde(default)]
    pub resume: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct GitSyncArgs {
    /// Sync direction: "push" (this computer -> machine) or "pull" (machine -> this computer).
    pub direction: String,
    /// Linked computer name or ID (from fleet.describe).
    pub machine: String,
    /// Git repository working directory on this computer (absolute or ~/).
    pub local_cwd: String,
    /// Git repository working directory on the linked computer (absolute or ~/).
    pub remote_cwd: String,
    /// Also transfer tracked staged/unstaged binary diff (`git diff HEAD --binary`, default true).
    #[serde(default)]
    pub include_uncommitted: Option<bool>,
    /// Discard uncommitted changes on the destination repo before syncing (default false; refuses with target_dirty otherwise).
    #[serde(default)]
    pub allow_dirty_target: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct ExecRunArgs {
    /// Absolute working directory on this computer; with machine, a directory on that computer inside its home ("~" allowed).
    pub cwd: String,
    /// Shell command, run as `sh -c <command>`.
    pub command: String,
    /// Seconds to wait before returning a task handle (1..=45, default 30). The command keeps running after that.
    #[serde(default)]
    pub timeout_s: Option<u64>,
    /// The computer to run on: "self" (default), or the name of a linked computer from fleet.describe (e.g. "mini"). The command runs in a Terminal there; no agent is started.
    #[serde(default)]
    pub machine: Option<String>,
    /// A name for a long-running command (a dev server, a watcher) on this computer or a linked machine: 1-64 of letters, digits, "." "_" "-". tasks.wait, tasks.cancel and tasks.read(what: "commands") find it by this name, in this or a later session. A second exec.run with a name that is still running is refused (name_in_use) with its task_id.
    #[serde(default)]
    pub name: Option<String>,
    /// Return as soon as the output contains this text (e.g. "Listening on", "ready in"); the command keeps running on this computer or the linked machine. The answer says ready: true, or false if timeout_s passed first.
    #[serde(default)]
    pub ready: Option<String>,
}

/// The longest `ready` text.
pub(crate) const MAX_READY_BYTES: usize = 256;

/// Whether `name` is a command name `exec.run` takes.
pub(crate) fn valid_command_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

impl ExecRunArgs {
    fn request(self) -> Result<RunRequest, CallToolResult> {
        if self.command.trim().is_empty() || self.command.len() > MAX_COMMAND_BYTES {
            return Err(invalid("command must be non-empty and at most 16 KiB"));
        }
        if self
            .name
            .as_deref()
            .is_some_and(|name| !valid_command_name(name))
        {
            return Err(invalid(
                "name must be 1-64 letters, digits, '.', '_' or '-'",
            ));
        }
        if self
            .ready
            .as_deref()
            .is_some_and(|ready| ready.is_empty() || ready.len() > MAX_READY_BYTES)
        {
            return Err(invalid("ready must be non-empty text of at most 256 bytes"));
        }
        Ok(RunRequest {
            cwd: directory(&self.cwd)?,
            command: self.command,
            timeout: wait_slice(self.timeout_s),
            client_ref: None,
            name: self.name,
            ready: self.ready,
        })
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct DelegateArgs {
    /// What the agent should do, in plain language.
    pub goal: String,
    /// Absolute project directory on this computer (any existing one).
    #[serde(default)]
    pub cwd: Option<String>,
    /// Agent to use, e.g. "claude", "codex", "opencode" or "cursor", run as an agent session. An agent this computer cannot run as a session is refused (feature_unsupported). Default: the primary agent. On a linked computer (machine) only agents that give each session its own tool credential take the goal (claude, cursor, antigravity, copilot, qoder, fx); default there: the first of those it has.
    #[serde(default)]
    pub agent_id: Option<String>,
    /// Agent mode, e.g. "build" or "plan".
    #[serde(default)]
    pub mode: Option<String>,
    /// Model id for the agent, e.g. "claude-haiku-5-5" (or "<provider_id>/<model_id>"). Default: the agent's default.
    #[serde(default)]
    pub model: Option<String>,
    /// Model variant (reasoning effort) from the model's catalog entry, e.g. "high". Applied only together with `model`; ignored otherwise.
    #[serde(default)]
    pub variant: Option<String>,
    /// The computer to run on: "self" (default), or the name of a linked computer from fleet.describe (e.g. "mini"); cwd is then a directory on that computer.
    #[serde(default)]
    pub machine: Option<String>,
    /// Ignored when placing the agent; a Terminal session id this computer does not have is refused.
    #[serde(default)]
    pub terminal: Option<String>,
    /// Optional task_id of a previous completed/idle sub-task you created: sends this goal as a follow-up in that same warm agent session instead of cold-starting a new session.
    #[serde(default)]
    pub reuse_task_id: Option<String>,
    /// Optional parallel barrier group key (<=128 chars): when delegating multiple async sub-tasks, Muqun holds individual notices until every task in the group settles and wakes you once with a combined summary.
    #[serde(default)]
    pub barrier_group: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct SkillReadArgs {
    /// Skill name, slug, or URI (`skill://muqun/<slug>/SKILL.md`). Omit to list available Muqun playbooks.
    #[serde(default)]
    pub name: Option<String>,
}

impl DelegateArgs {
    /// `machine_id`/`label`: this computer's, so `cwd` is checked here only
    /// when the task runs here; another computer checks its own (`~` too).
    fn request(
        self,
        machine_id: &str,
        label: &str,
        peers: &[String],
    ) -> Result<DelegateRequest, CallToolResult> {
        if !valid_goal(&self.goal) {
            return Err(invalid("goal must be non-empty and at most 32 KiB"));
        }
        let names = [
            &self.agent_id,
            &self.mode,
            &self.model,
            &self.variant,
            &self.terminal,
        ];
        if !names.iter().filter_map(|n| n.as_deref()).all(valid_name) {
            return Err(invalid(
                "agent_id, mode, model, variant and terminal must be non-empty and at most 256 bytes",
            ));
        }
        let here = is_self(self.machine.as_deref(), machine_id, label, peers);
        let cwd = match self.cwd {
            Some(cwd) if here => Some(directory(&cwd)?.to_string_lossy().into_owned()),
            Some(cwd) if !cwd.is_empty() && cwd.len() <= 4096 => Some(cwd),
            Some(_) => return Err(invalid("cwd must be a directory path")),
            None => None,
        };
        Ok(DelegateRequest {
            computer_ids: Vec::new(),
            delivery: None,
            goal: self.goal,
            cwd,
            agent_id: self.agent_id,
            mode: self.mode,
            model: self.model,
            variant: self.variant,
            machine: self.machine,
            label: None,
            mentions: Vec::new(),
            client_ref: None,
            session_id: self.terminal,
            attachments: Vec::new(),
        })
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaitFor {
    #[default]
    All,
    Any,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct WaitArgs {
    /// A single task_id from tasks.delegate or exec.run.
    #[serde(default)]
    pub task_id: Option<String>,
    /// Instead of task_id: the name an exec.run command was started with (the running one, else the newest). Use timeout_s 1 to read a server's latest output without waiting.
    #[serde(default)]
    pub name: Option<String>,
    /// Batch parallel wait: up to 16 task_ids to wait on concurrently in one call (avoids multi-turn polling loops).
    #[serde(default)]
    pub task_ids: Option<Vec<String>>,
    /// With task_ids: "all" (default) waits until every task settles or timeout; "any" returns as soon as the first task settles.
    #[serde(default)]
    pub wait_for: Option<WaitFor>,
    /// Seconds to wait (1..=45, default 30). Call again while work is still running.
    #[serde(default)]
    pub timeout_s: Option<u64>,
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum What {
    Summary,
    Timeline,
    /// The named commands this caller started with exec.run.
    Commands,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct ReadArgs {
    /// A task_id you created. Leave it out to ask whether this session is
    /// working on a Muqun task, and which (its summary lists the computers
    /// the user named, `mentions`).
    #[serde(default)]
    pub task_id: Option<String>,
    /// "summary": the task as it stands. "timeline": its recent agent items. "commands" (no task_id): the named long-running commands you started with exec.run, running ones first.
    #[serde(default = "summary")]
    pub what: What,
    /// Timeline only: items after this cursor (from a previous read).
    #[serde(default)]
    pub cursor: Option<u64>,
}

fn summary() -> What {
    What::Summary
}

impl ReadArgs {
    fn what(&self) -> ReadWhat {
        match self.what {
            What::Summary | What::Commands => ReadWhat::Summary,
            What::Timeline => ReadWhat::Timeline,
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct CancelArgs {
    /// A task_id you created.
    #[serde(default)]
    pub task_id: String,
    /// Instead of task_id: the name of a running exec.run command you started. Cancelling sends it Ctrl-C.
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct CompleteArgs {
    /// The task you are working on; default: the one this session was given.
    #[serde(default)]
    pub task_id: Option<String>,
    /// What was done -- or, blocked, why you stopped -- in one line (cut to
    /// 240 characters).
    pub summary: String,
    /// `done` (the default) when the task is finished; `blocked` when you
    /// stopped because you need the user: a missing file, an unclear
    /// request, a permission you cannot get. The user answers in this
    /// session and you go on; call tasks.complete again when it is done.
    #[serde(default)]
    pub outcome: Outcome,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct SendArgs {
    /// Target worker task_id returned by tasks.delegate.
    pub task_id: String,
    /// Message to deliver into that worker's session (mid-turn requirement update, steering correction, or code-review rework instructions).
    pub message: String,
    /// When the target session is currently working: "steer" (default, inject into the active turn at the next tool boundary) or "queue" (deliver right after the current turn). When idle/completed, resumes the same warm session immediately.
    #[serde(default)]
    pub delivery: Option<String>,
    /// Optional barrier group key (<=128 chars) for wakeup coalescing when the target settles.
    #[serde(default)]
    pub barrier_group: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct HubSearchToolsArgs {
    /// Optional keywords to search across upstream MCP tool names, servers, and descriptions. Omit to list available servers and top tools.
    #[serde(default)]
    pub query: Option<String>,
    /// Optional upstream server id to restrict search to.
    #[serde(default)]
    pub server: Option<String>,
    /// "summary" (default, compact name + description) or "schema" (includes inputSchema for calling).
    #[serde(default)]
    pub detail: Option<String>,
    /// Maximum tools to return (1..=50, default 20).
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct HubCallToolArgs {
    /// Registered upstream MCP server id (from hub.search_tools).
    pub server: String,
    /// Upstream tool name (from hub.search_tools).
    pub tool: String,
    /// JSON object of arguments for the upstream tool.
    #[serde(default)]
    pub arguments: Option<Value>,
}

#[derive(Clone)]
pub(crate) struct MuqunMcp {
    state: AppState,
    /// Who is calling; work is attributed to it.
    session: AssistantSession,
    /// Whether the caller was started for a task ([`started_for_task`]):
    /// its instructions then say so plainly.
    in_task: bool,
    /// The computers the task's agent may hand work to ([`fleet_line`]),
    /// told in its instructions.
    fleet: Option<String>,
    /// Whether `tools/list`, `get_tool`, and instructions expose underscore
    /// tool names (`exec_run`, `fleet_list`, …) for strict hosts like
    /// Antigravity whose tool-name validator forbids dots. `tools/call`
    /// always accepts both dotted and underscore spellings.
    underscore_tool_names: bool,
    /// A task-session token (`session_tokens`): only
    /// [`super::session_tokens::ALLOWED_TOOLS`] are listed and served.
    task_session: bool,
    tool_router: ToolRouter<Self>,
}

/// Canonical dotted built-in tool names paired with their underscore aliases
/// (`^[a-zA-Z0-9_-]{1,64}$`, even with host prefixes like `mcp_muqun_`).
const BUILTIN_TOOL_ALIASES: &[(&str, &str)] = &[
    ("exec.run", "exec_run"),
    ("files.present", "files_present"),
    ("files.transfer", "files_transfer"),
    ("fleet.describe", "fleet_describe"),
    ("fleet.list", "fleet_list"),
    ("git.sync", "git_sync"),
    ("hub.call_tool", "hub_call_tool"),
    ("hub.search_tools", "hub_search_tools"),
    ("skills.read", "skills_read"),
    ("tasks.cancel", "tasks_cancel"),
    ("tasks.complete", "tasks_complete"),
    ("tasks.delegate", "tasks_delegate"),
    ("tasks.read", "tasks_read"),
    ("tasks.send", "tasks_send"),
    ("tasks.wait", "tasks_wait"),
];

pub(crate) fn canonical_tool_name(name: &str) -> Option<&'static str> {
    BUILTIN_TOOL_ALIASES
        .iter()
        .find(|&&(dotted, underscored)| name == dotted || name == underscored)
        .map(|&(dotted, _)| dotted)
}

fn underscore_tool_name(name: &str) -> Option<&'static str> {
    BUILTIN_TOOL_ALIASES
        .iter()
        .find(|&&(dotted, underscored)| name == dotted || name == underscored)
        .map(|&(_, underscored)| underscored)
}

fn rewrite_tool_names_to_underscore(text: &str) -> String {
    let mut out = text.to_owned();
    for &(dotted, underscored) in BUILTIN_TOOL_ALIASES {
        out = out.replace(dotted, underscored);
    }
    out
}

pub(crate) fn agent_uses_underscore_tool_names(agent_id: &str) -> bool {
    agent_id == "antigravity"
}

fn session_uses_underscore_tool_names(session: &AssistantSession) -> bool {
    match &session.binding {
        crate::mcp::tokens::TokenBinding::Runtime { agent_id }
        | crate::mcp::tokens::TokenBinding::Agent { agent_id } => {
            agent_uses_underscore_tool_names(agent_id)
        }
        crate::mcp::tokens::TokenBinding::Pane { .. }
        | crate::mcp::tokens::TokenBinding::Task { .. } => false,
    }
}

pub(crate) async fn uses_underscore_tool_names(
    state: &AppState,
    session: &AssistantSession,
) -> bool {
    if session_uses_underscore_tool_names(session) {
        return true;
    }
    if let crate::mcp::tokens::TokenBinding::Task { .. } = &session.binding {
        if super::session_tokens::agent_of_label(&session.label)
            .is_some_and(agent_uses_underscore_tool_names)
        {
            return true;
        }
    }
    let Some(task) = task_of(state, session).await else {
        return false;
    };
    match &task.binding {
        TaskBinding::AgentSession { agent_id, .. } => agent_uses_underscore_tool_names(agent_id),
        TaskBinding::Pane {
            agent_id: Some(agent_id),
            ..
        } => agent_uses_underscore_tool_names(agent_id),
        _ => false,
    }
}

static CACHED_TOOL_ROUTER: OnceLock<ToolRouter<MuqunMcp>> = OnceLock::new();

/// Preview metadata for every built-in tool served on `/mcp`, derived directly
/// from the cached `ToolRouter` so the management UI stays in sync.
pub(crate) fn builtin_tool_previews() -> Vec<super::hub::UpstreamToolPreview> {
    let mut tools: Vec<super::hub::UpstreamToolPreview> = CACHED_TOOL_ROUTER
        .get_or_init(MuqunMcp::tool_router)
        .list_all()
        .into_iter()
        .map(|tool| super::hub::UpstreamToolPreview {
            name: tool.name.to_string(),
            description: tool.description.map(|d| d.to_string()).unwrap_or_default(),
            input_schema: super::hub::preview_input_schema(Value::Object(
                (*tool.input_schema).clone(),
            )),
        })
        .collect();
    tools.sort_by(|a, b| a.name.cmp(&b.name));
    tools
}

#[tool_router(router = tool_router)]
impl MuqunMcp {
    pub(crate) fn new(state: AppState, session: AssistantSession) -> Self {
        let tool_router = CACHED_TOOL_ROUTER.get_or_init(Self::tool_router).clone();
        let underscore_tool_names = session_uses_underscore_tool_names(&session);
        Self {
            state,
            session,
            in_task: false,
            fleet: None,
            underscore_tool_names,
            task_session: false,
            tool_router,
        }
    }

    /// The handler for a task-session token: its own task, nothing more.
    pub(crate) fn task_session(mut self, task_session: bool) -> Self {
        self.task_session = task_session;
        self
    }

    /// Whether this caller may call (and see) the tool `name` (canonical).
    fn permits(&self, name: &str) -> bool {
        !self.task_session || super::session_tokens::ALLOWED_TOOLS.contains(&name)
    }

    /// The computers the task's agent may hand work to ([`fleet_line`]).
    pub(crate) fn fleet(mut self, fleet: Option<String>) -> Self {
        self.fleet = fleet;
        self
    }

    /// The handler for a caller that [`started_for_task`] says is a task.
    pub(crate) fn in_task(mut self, in_task: bool) -> Self {
        self.in_task = in_task;
        self
    }

    /// Expose underscore tool names (`exec_run`, `fleet_list`, …) to strict
    /// hosts whose MCP tool-name validator rejects dots.
    pub(crate) fn underscore_tool_names(mut self, enabled: bool) -> Self {
        self.underscore_tool_names = enabled;
        self
    }

    fn format_tool(&self, mut tool: rmcp::model::Tool) -> rmcp::model::Tool {
        if self.underscore_tool_names {
            if let Some(underscored) = underscore_tool_name(tool.name.as_ref()) {
                tool.name = std::borrow::Cow::Borrowed(underscored);
            }
            if let Some(desc) = tool.description {
                tool.description = Some(std::borrow::Cow::Owned(rewrite_tool_names_to_underscore(
                    desc.as_ref(),
                )));
            }
        }
        tool
    }

    fn by(&self) -> TaskPrincipal {
        self.session.principal()
    }

    /// The task id of the command this caller started as `name`: the one
    /// still running, else the newest; or the tool error to answer.
    async fn named(&self, name: &str) -> Result<String, CallToolResult> {
        match self.state.tasks.named_commands(&self.by(), Some(name)).await {
            Ok(found) => found
                .first()
                .map(|task| task.id.0.clone())
                .ok_or_else(|| {
                    fail(
                        "task_not_found",
                        &format!("You started no command named {name}; tasks.read(what: \"commands\") lists yours."),
                    )
                }),
            Err(error) => Err(task_error(TaskError::from(error))),
        }
    }

    #[tool(
        name = "fleet.list",
        description = "List this computer and linked computers with OS, reachability, and load."
    )]
    async fn fleet_list(&self) -> Result<CallToolResult, ErrorData> {
        let machines = self.state.fleet.list(&self.state).await;
        Ok(ok(json!({ "machines": machines })))
    }

    #[tool(
        name = "fleet.describe",
        description = "Inspect a computer's agents, models, live quota health, toolchains, and peers (omit machine for self + peer summaries)."
    )]
    async fn fleet_describe(
        &self,
        Parameters(args): Parameters<DescribeArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let fleet = &self.state.fleet;
        Ok(
            match fleet.describe(&self.state, args.machine.as_deref()).await {
                Ok(manifest) => ok(manifest),
                Err(DescribeError::Unknown(known)) => fail(
                    "machine_unknown",
                    &format!(
                        "Unknown machine. Known: self{}.",
                        known
                            .iter()
                            .map(|name| format!(", {name}"))
                            .collect::<String>()
                    ),
                ),
                Err(DescribeError::Unreachable(name)) => fail(
                    "machine_unreachable",
                    &format!("{name} cannot be reached right now."),
                ),
                Err(DescribeError::NoManifest(name)) => fail(
                    "manifest_unavailable",
                    &format!("{name} answers but did not say what it offers."),
                ),
                Err(DescribeError::Unauthorized(name)) => fail(
                    "unauthorized",
                    &format!("{name} no longer accepts this computer; link again from your phone."),
                ),
            },
        )
    }

    #[tool(
        name = "files.present",
        description = "Present a file on this computer or a linked machine for preview/download in Muqun Desktop/App."
    )]
    async fn present_file(
        &self,
        Parameters(args): Parameters<PresentFileArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let config = &self.state.config;
        if is_self(
            args.machine.as_deref(),
            &config.server_id,
            &config.label,
            &self.state.peers.selectors(),
        ) {
            return Ok(match super::files::present(&self.state, args.path).await {
                Ok(value) => ok(value),
                Err(_) => fail(
                    "file_unavailable",
                    "File unavailable; check this computer’s file permissions and the path",
                ),
            });
        }
        let machine = args.machine.as_deref().unwrap_or_default();
        let call = lineage::Call {
            tool: "files.present",
            args: vec![("path", &args.path), ("machine", machine)],
        };
        let by = match lineage::requested_for_forwarding(&self.state, &self.session, &call).await {
            Ok(by) => by,
            Err(error) => return Ok(task_error(error)),
        };
        if let Err(error) = self.state.tasks.allow_forwarding(&by, machine).await {
            return Ok(task_error(error));
        }
        let Some(peer) = self.state.peers.resolve(machine).await else {
            return Ok(fail("unknown_machine", "Computer is not linked"));
        };
        let client = match crate::fleet::peer_client::PeerClient::for_peer(&peer) {
            Ok(client) => client,
            Err(_) => return Ok(fail("unavailable", "Computer is unavailable")),
        };
        Ok(match client.json(reqwest::Method::POST, "/api/mcp/files/present", Some(&json!({"path": args.path}))).await {
            Ok(value) if value["server_id"].as_str() == Some(peer.server_id.as_str()) => ok(value),
            Ok(_) => fail("identity_mismatch", "Computer identity did not match"),
            Err(_) => fail("unavailable", "File unavailable; check the computer connection, permissions and Gateway version"),
        })
    }

    #[tool(
        name = "files.transfer",
        description = "Transfer a file between this computer and a linked machine over Muqun's encrypted peer transport with chunked resumable upload/download and SHA-256 verification (no SSH required)."
    )]
    async fn files_transfer(
        &self,
        Parameters(args): Parameters<TransferFileArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let direction = match super::transfer::Direction::parse(&args.direction) {
            Ok(dir) => dir,
            Err(err) => return Ok(fail(&err.code, &err.message)),
        };
        let machine = args.machine.trim();
        let config = &self.state.config;
        if machine.is_empty()
            || is_self(
                Some(machine),
                &config.server_id,
                &config.label,
                &self.state.peers.selectors(),
            )
        {
            return Ok(invalid(
                "machine must name a linked computer, not this computer",
            ));
        }
        let call = lineage::Call {
            tool: "files.transfer",
            args: vec![
                ("direction", &args.direction),
                ("machine", machine),
                ("local_path", &args.local_path),
                ("remote_path", &args.remote_path),
            ],
        };
        let by = match lineage::requested_for_forwarding(&self.state, &self.session, &call).await {
            Ok(by) => by,
            Err(error) => return Ok(task_error(error)),
        };
        if let Err(error) = self.state.tasks.allow_forwarding(&by, machine).await {
            return Ok(task_error(error));
        }
        let Some(peer) = self.state.peers.resolve(machine).await else {
            return Ok(fail("unknown_machine", "Computer is not linked"));
        };
        let request = super::transfer::TransferRequest {
            direction,
            local_path: args.local_path,
            remote_path: args.remote_path,
            overwrite: args.overwrite.unwrap_or(false),
            resume: args.resume.unwrap_or(true),
        };
        Ok(match super::transfer::transfer_file(&peer, request).await {
            Ok(outcome) => ok(serde_json::to_value(outcome).unwrap_or_else(|_| json!({}))),
            Err(err) => fail(&err.code, &err.message),
        })
    }

    #[tool(
        name = "git.sync",
        description = "Sync Git commits (via incremental git bundle) and optional uncommitted diffs between this computer and a linked machine over Muqun's encrypted peer transport (no SSH required)."
    )]
    async fn git_sync(
        &self,
        Parameters(args): Parameters<GitSyncArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let direction = match super::transfer::Direction::parse(&args.direction) {
            Ok(dir) => dir,
            Err(err) => return Ok(fail(&err.code, &err.message)),
        };
        let machine = args.machine.trim();
        let config = &self.state.config;
        if machine.is_empty()
            || is_self(
                Some(machine),
                &config.server_id,
                &config.label,
                &self.state.peers.selectors(),
            )
        {
            return Ok(invalid(
                "machine must name a linked computer, not this computer",
            ));
        }
        let call = lineage::Call {
            tool: "git.sync",
            args: vec![
                ("direction", &args.direction),
                ("machine", machine),
                ("local_cwd", &args.local_cwd),
                ("remote_cwd", &args.remote_cwd),
            ],
        };
        let by = match lineage::requested_for_forwarding(&self.state, &self.session, &call).await {
            Ok(by) => by,
            Err(error) => return Ok(task_error(error)),
        };
        if let Err(error) = self.state.tasks.allow_forwarding(&by, machine).await {
            return Ok(task_error(error));
        }
        let Some(peer) = self.state.peers.resolve(machine).await else {
            return Ok(fail("unknown_machine", "Computer is not linked"));
        };
        let request = super::transfer::GitSyncRequest {
            direction,
            local_cwd: args.local_cwd,
            remote_cwd: args.remote_cwd,
            include_uncommitted: args.include_uncommitted.unwrap_or(true),
            allow_dirty_target: args.allow_dirty_target.unwrap_or(false),
        };
        Ok(match super::transfer::git_sync(&peer, request).await {
            Ok(outcome) => ok(serde_json::to_value(outcome).unwrap_or_else(|_| json!({}))),
            Err(err) => fail(&err.code, &err.message),
        })
    }

    #[tool(
        name = "exec.run",
        description = "Run a shell command in a Terminal on this computer or a linked one. Returns its exit code and output within timeout_s (<=45s), else a task_id while it keeps running. Use it, with name and ready, for anything that must keep running (dev server, watcher, daemon, long build): a Terminal survives a Muqun Gateway restart, while what you start in the background with your own shell tool is stopped then. Prefer this over SSH or tasks.delegate for commands and scripts."
    )]
    async fn exec_run(
        &self,
        Parameters(args): Parameters<ExecRunArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let (command, cwd) = (args.command.clone(), args.cwd.clone());
        if args
            .name
            .as_deref()
            .is_some_and(|name| !valid_command_name(name))
        {
            return Ok(invalid(
                "name must be 1-64 letters, digits, '.', '_' or '-'",
            ));
        }
        if args
            .ready
            .as_deref()
            .is_some_and(|ready| ready.is_empty() || ready.len() > MAX_READY_BYTES)
        {
            return Ok(invalid("ready must be non-empty text of at most 256 bytes"));
        }
        if let Some(name) = args.name.as_deref() {
            match self
                .state
                .tasks
                .named_commands(&self.by(), Some(name))
                .await
            {
                Ok(found) => {
                    if let Some(running) = found.first().filter(|task| !task.state.is_terminal()) {
                        return Ok(CallToolResult::error(vec![ContentBlock::text(
                            json!({
                                "error": "name_in_use",
                                "message": format!(
                                    "A command named {name} is still running. Read its output with tasks.wait(name), or stop it with tasks.cancel(name) before starting it again."
                                ),
                                "task_id": running.id.0,
                            })
                            .to_string(),
                        )]));
                    }
                }
                Err(error) => return Ok(task_error(TaskError::from(error))),
            }
        }
        let config = &self.state.config;
        let peers = self.state.peers.selectors();
        if !is_self(
            args.machine.as_deref(),
            &config.server_id,
            &config.label,
            &peers,
        ) {
            return self.exec_run_on(args).await;
        }
        let request = match args.request() {
            Ok(request) => request,
            Err(refused) => return Ok(refused),
        };
        let call = lineage::Call {
            tool: "exec.run",
            args: vec![("command", &command), ("cwd", &cwd)],
        };
        let by = lineage::requested(&self.state, &self.session, &call).await;
        let run = self.state.tasks.run(&self.state, by, request).await;
        reply(run.map(|handle| {
            let mut result = command_result(handle);
            super::files::attach_output(&mut result, &config.server_id, &config.label, true);
            result
        }))
    }

    /// `exec.run` with `machine`: a command task on that computer, mirrored
    /// here; its exit code and output tail come back when it ends within the
    /// wait, else a handle for `tasks.wait`, and the caller is told when it
    /// ends.
    async fn exec_run_on(&self, args: ExecRunArgs) -> Result<CallToolResult, ErrorData> {
        if args.command.trim().is_empty() || args.command.len() > MAX_COMMAND_BYTES {
            return Ok(invalid("command must be non-empty and at most 16 KiB"));
        }
        if args.cwd.is_empty() || args.cwd.len() > 4096 {
            return Ok(invalid("cwd must be a directory path"));
        }
        let requested_name = args.name.clone();
        let requested_ready = args.ready.is_some();
        let machine = args.machine.clone().unwrap_or_default();
        let call = lineage::Call {
            tool: "exec.run",
            args: vec![
                ("command", &args.command),
                ("cwd", &args.cwd),
                ("machine", &machine),
            ],
        };
        let by = match lineage::requested_for_forwarding(&self.state, &self.session, &call).await {
            Ok(by) => by,
            Err(error) => return Ok(task_error(error)),
        };
        let caller = lineage::caller_session(&self.state, &self.session, &call).await;
        let run = self
            .state
            .tasks
            .run_on(
                &self.state,
                by,
                &machine,
                args.command,
                Some(args.cwd),
                wait_slice(args.timeout_s),
                args.name,
                args.ready,
            )
            .await;
        let run = match run {
            Ok(run) => run,
            Err(error) => return Ok(task_error(error)),
        };
        let id = TaskId(run.task.task_id.clone());
        if !run.task.state.is_terminal() {
            if let Some(caller) = caller {
                self.state.tasks.notify(&id, &caller).await;
            }
        }
        let machine = match &run.task.binding {
            TaskBinding::Peer { peer_name, .. } => peer_name.clone(),
            _ => machine,
        };
        let server_id = match &run.task.binding {
            TaskBinding::Peer { peer_server_id, .. } => peer_server_id.as_str(),
            _ => "",
        };
        let reduced = run
            .stdout_tail
            .as_deref()
            .map(|raw| super::reducer::reduce_command_output(raw, run.exit_code, 10 * 1024));
        let stdout_tail = reduced.as_ref().map(|r| r.stdout_tail.as_str());
        let mut result = json!({
            "task_id": run.task.task_id, "state":run.task.state,
            "exit_code":run.exit_code, "stdout_tail":stdout_tail, "machine":machine,
        });
        if let Some(name) = run.task.label.as_ref().or(requested_name.as_ref()) {
            result["name"] = json!(name);
            result["ready"] = json!(run.ready);
        } else if requested_ready {
            result["ready"] = json!(run.ready);
        }
        if let Some(ref reduced) = reduced {
            if !reduced.key_errors.is_empty() {
                result["key_errors"] = json!(reduced.key_errors);
            }
            if reduced.omitted_lines > 0 {
                result["omitted_lines"] = json!(reduced.omitted_lines);
                result["original_bytes"] = json!(reduced.original_bytes);
            }
            if reduced.redacted {
                result["redacted"] = json!(true);
            }
        }
        super::files::attach_output(&mut result, server_id, &machine, false);
        Ok(ok(result))
    }

    #[tool(
        name = "tasks.delegate",
        description = "Delegate a goal to a coding agent session on this computer or a linked machine (supports reuse_task_id for warm local sessions and barrier_group for single-wakeup parallel fan-out). Returns task_id; end your turn for long jobs. A session on a linked computer can only read and complete its own task there: it cannot run commands or hand work on through Muqun."
    )]
    async fn tasks_delegate(
        &self,
        Parameters(args): Parameters<DelegateArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let goal = args.goal.clone();
        let machine = args.machine.clone();
        let reuse_task_id = args
            .reuse_task_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let barrier_group = match args.barrier_group.as_deref() {
            Some(raw) => {
                let trimmed = raw.trim();
                if !crate::tasks::domain::valid_barrier_group(trimmed) {
                    return Ok(invalid(
                        "barrier_group must be non-empty, at most 128 bytes, and contain no control characters",
                    ));
                }
                Some(trimmed.to_owned())
            }
            None => None,
        };
        let config = &self.state.config;
        let peers = self.state.peers.selectors();
        let mut request = match args.request(&config.server_id, &config.label, &peers) {
            Ok(request) => request,
            Err(refused) => return Ok(refused),
        };
        let mut call = lineage::Call {
            tool: "tasks.delegate",
            args: vec![("goal", &goal)],
        };
        let remote = !is_self(machine.as_deref(), &config.server_id, &config.label, &peers);
        let by = if remote {
            if let Some(machine) = machine.as_deref() {
                call.args.push(("machine", machine));
            }
            match lineage::requested_for_forwarding(&self.state, &self.session, &call).await {
                Ok(by) => by,
                Err(error) => return Ok(task_error(error)),
            }
        } else {
            lineage::requested(&self.state, &self.session, &call).await
        };
        let caller = lineage::caller_session(&self.state, &self.session, &call).await;
        let caller_parent_asid = lineage::caller_asid(&self.state, &self.session, &call).await;
        let view = if let Some(reuse_id) = reuse_task_id {
            if remote {
                return Ok(invalid(
                    "reuse_task_id is only supported for sub-tasks on this computer",
                ));
            }
            let prev = match self.state.tasks.owned(&self.by(), &TaskId(reuse_id)).await {
                Ok(task) => task,
                Err(error) => return Ok(task_error(error)),
            };
            let TaskBinding::AgentSession { agent_id, asid } = prev.binding else {
                return Ok(invalid(
                    "reuse_task_id must refer to an agent session sub-task",
                ));
            };
            if request.agent_id.is_none() {
                request.agent_id = Some(agent_id);
            }
            let auto_approve = self.state.config.allow_remote_auto_approve;
            match self
                .state
                .tasks
                .delegate_in_session(
                    &self.state,
                    by,
                    request,
                    Some(&asid),
                    None,
                    auto_approve,
                    None,
                )
                .await
            {
                Ok(view) => view,
                Err(error) => return Ok(task_error(error)),
            }
        } else {
            crate::orchestration::apply_worker_pool_defaults(
                &self.state.db,
                caller_parent_asid.as_deref(),
                by.parent.as_ref().map(|t| t.0.as_str()),
                &mut request,
                remote,
            )
            .await;
            let auto_approve = self.state.config.allow_remote_auto_approve;
            match self
                .state
                .tasks
                .delegate_in_session(&self.state, by, request, None, None, auto_approve, None)
                .await
            {
                Ok(view) => view,
                Err(error) => return Ok(task_error(error)),
            }
        };
        if let (
            Some(parent_asid),
            TaskBinding::AgentSession {
                agent_id: child_agent,
                asid: child_asid,
            },
        ) = (&caller_parent_asid, &view.binding)
        {
            if child_asid != parent_asid {
                let _ = crate::orchestration::record_session_parent(
                    &self.state.db,
                    child_asid.clone(),
                    parent_asid.clone(),
                    Some(view.task_id.clone()),
                    crate::tasks::domain::now_ms(),
                )
                .await;
                if let Some(child_mgr) = self
                    .state
                    .agent_runtime
                    .manager_for_agent(child_agent)
                    .await
                {
                    let _ = child_mgr
                        .mirror()
                        .merge_session_fields(
                            &crate::agents::domain::AgentSessionId(child_asid.clone()),
                            crate::agents::adapters::memory_mirror::SessionPatch {
                                parent_id: Some(parent_asid.clone()),
                                ..Default::default()
                            },
                        )
                        .await;
                }
            }
        }
        let id = TaskId(view.task_id.clone());
        if let Some(caller) = caller {
            self.state
                .tasks
                .notify_with_barrier(&id, &caller, barrier_group.as_deref())
                .await;
        }
        if let (Some(parent), Ok(Some(child))) = (
            view.parent_task_id.as_ref(),
            self.state.tasks.task(&id).await,
        ) {
            let parent = TaskId(parent.clone());
            self.state.tasks.waits_on(&parent, &child).await;
        }
        let mut body = json!(view);
        if let Some(ref p_asid) = caller_parent_asid {
            body["parent_asid"] = json!(p_asid);
        }
        if let Some(group) = barrier_group {
            body["barrier_group"] = json!(group);
        }
        // The create went out and got no answer: whether it started is unknown.
        if let TaskBinding::Peer {
            remote_task_id,
            peer_name,
            ..
        } = &view.binding
        {
            if remote_task_id.is_empty() {
                body["note"] = json!(format!(
                    "Unknown: {peer_name} did not answer in time, so the task may have started there. \
                     Wait on this task_id: it follows that task once {peer_name} answers, or fails if it never started. \
                     Do not delegate it again."
                ));
            }
        }
        Ok(ok(body))
    }

    #[tool(
        name = "tasks.send",
        description = "Send a message directly to a delegated worker session by task_id (mid-turn steering update while it is working, or review rework / follow-up instructions to resume its warm session without losing context). Works across local and linked computers."
    )]
    async fn tasks_send(
        &self,
        Parameters(args): Parameters<SendArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let tid = args.task_id.trim();
        if tid.is_empty() {
            return Ok(invalid("task_id must not be empty"));
        }
        let barrier_group = match args.barrier_group.as_deref() {
            Some(raw) => {
                let trimmed = raw.trim();
                if !crate::tasks::domain::valid_barrier_group(trimmed) {
                    return Ok(invalid(
                        "barrier_group must be non-empty, at most 128 bytes, and contain no control characters",
                    ));
                }
                Some(trimmed.to_owned())
            }
            None => None,
        };
        let call = lineage::Call {
            tool: "tasks.send",
            args: vec![("task_id", tid)],
        };
        let caller = lineage::caller_session(&self.state, &self.session, &call).await;
        let id = TaskId(tid.to_owned());
        let view = match self
            .state
            .tasks
            .send_to_task(
                &self.state,
                &self.by(),
                !self.task_session,
                &id,
                &args.message,
                args.delivery.as_deref(),
            )
            .await
        {
            Ok(view) => view,
            Err(error) => return Ok(task_error(error)),
        };
        if let Some(caller) = caller {
            self.state
                .tasks
                .notify_with_barrier(&id, &caller, barrier_group.as_deref())
                .await;
        }
        let mut body = json!(view);
        if let Some(group) = barrier_group {
            body["barrier_group"] = json!(group);
        }
        Ok(ok(body))
    }

    #[tool(
        name = "tasks.wait",
        description = "Wait <=45s for one task_id (or a named exec.run command: name) or parallel task_ids (up to 16, wait_for: \"all\"|\"any\") to settle; returns compact redacted summary, key_errors and a command's latest output (stdout_tail). For long jobs, end your turn instead of polling."
    )]
    async fn tasks_wait(
        &self,
        Parameters(args): Parameters<WaitArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let slice = wait_slice(args.timeout_s);
        let batch_ids: Vec<String> = args
            .task_ids
            .unwrap_or_default()
            .into_iter()
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty())
            .fold(Vec::new(), |mut acc, id| {
                if !acc.contains(&id) {
                    acc.push(id);
                }
                acc
            });

        if !batch_ids.is_empty() {
            if batch_ids.len() > 16 {
                return Ok(invalid("task_ids accepts at most 16 tasks per call"));
            }
            let wait_for = args.wait_for.unwrap_or_default();
            let by = self.by();
            let tasks = &self.state.tasks;
            let results: Vec<(String, Result<crate::tasks::service::Waited, TaskError>)> =
                match wait_for {
                    WaitFor::All => {
                        let futs = batch_ids.iter().map(|raw_id| {
                            let id = TaskId(raw_id.clone());
                            let raw = raw_id.clone();
                            let by = by.clone();
                            async move {
                                let res = tasks.wait(&self.state, &by, &id, slice).await;
                                (raw, res)
                            }
                        });
                        futures::future::join_all(futs).await
                    }
                    WaitFor::Any => {
                        let mut futs: Vec<_> = batch_ids
                            .iter()
                            .enumerate()
                            .map(|(idx, raw_id)| {
                                let id = TaskId(raw_id.clone());
                                let raw = raw_id.clone();
                                let by = by.clone();
                                Box::pin(async move {
                                    let res = tasks.wait(&self.state, &by, &id, slice).await;
                                    (idx, raw, res)
                                })
                            })
                            .collect();
                        let ((winner_idx, winner_id, winner_res), _, _rest) =
                            futures::future::select_all(futs.drain(..)).await;
                        // Snapshot the other tasks immediately without waiting further.
                        let mut ordered: Vec<
                            Option<(String, Result<crate::tasks::service::Waited, TaskError>)>,
                        > = (0..batch_ids.len()).map(|_| None).collect();
                        ordered[winner_idx] = Some((winner_id, winner_res));
                        for (idx, raw_id) in batch_ids.iter().enumerate() {
                            if ordered[idx].is_some() {
                                continue;
                            }
                            let id = TaskId(raw_id.clone());
                            let snap = tasks
                                .wait(&self.state, &by, &id, Duration::from_millis(1))
                                .await;
                            ordered[idx] = Some((raw_id.clone(), snap));
                        }
                        ordered.into_iter().flatten().collect()
                    }
                };

            let mut entries = Vec::with_capacity(results.len());
            let mut settled_count = 0usize;
            for (raw_id, res) in results {
                match res {
                    Ok(mut waited) => {
                        let id = TaskId(raw_id.clone());
                        tasks.told(&id, waited.task.state).await;
                        let key_errors = sanitize_waited(&mut waited);
                        let settled = waited.task.state.is_terminal()
                            || matches!(
                                waited.task.state,
                                crate::tasks::domain::TaskState::Waiting
                                    | crate::tasks::domain::TaskState::IdleUnconfirmed
                            );
                        if settled {
                            settled_count += 1;
                        }
                        let mut entry = json!({
                            "task_id": waited.task.task_id,
                            "state": waited.task.state,
                            "summary": waited.task.summary,
                        });
                        if let Some(code) = waited.task.exit_code {
                            entry["exit_code"] = json!(code);
                        }
                        if let Some(answer) = waited.answer {
                            entry["answer"] = json!(answer);
                        }
                        if let Some(tail) = waited.stdout_tail {
                            entry["stdout_tail"] = json!(tail);
                        }
                        if !key_errors.is_empty() {
                            entry["key_errors"] = json!(key_errors);
                        }
                        entries.push(entry);
                    }
                    Err(err) => {
                        entries.push(json!({
                            "task_id": raw_id,
                            "error": err.to_string(),
                        }));
                    }
                }
            }
            let total = entries.len();
            return Ok(ok(json!({
                "wait_for": match wait_for {
                    WaitFor::All => "all",
                    WaitFor::Any => "any",
                },
                "all_settled": settled_count == total,
                "settled_count": settled_count,
                "total": total,
                "tasks": entries,
            })));
        }

        let named = match args.name.as_deref() {
            Some(name) => match self.named(name).await {
                Ok(id) => Some(id),
                Err(refused) => return Ok(refused),
            },
            None => None,
        };
        let Some(raw_id) = named.or_else(|| {
            args.task_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        }) else {
            return Ok(invalid("either task_id, task_ids or name must be provided"));
        };
        let id = TaskId(raw_id);
        let tasks = &self.state.tasks;
        let waited = tasks.wait(&self.state, &self.by(), &id, slice).await;
        // What a wait answers is not told again into the caller's session.
        if let Ok(waited) = &waited {
            tasks.told(&id, waited.task.state).await;
        }
        Ok(match waited {
            Ok(mut waited) => {
                let key_errors = sanitize_waited(&mut waited);
                let mut payload = json!(waited);
                if !key_errors.is_empty() {
                    payload["key_errors"] = json!(key_errors);
                }
                ok(with_reminder(&self.state, payload, &id).await)
            }
            Err(error) => task_error(error),
        })
    }

    #[tool(
        name = "tasks.read",
        description = "Read a delegated task's summary or timeline. Omit task_id to check your own active Muqun task and user-named machines (mentions); what: \"commands\" lists the named commands you started with exec.run."
    )]
    async fn tasks_read(
        &self,
        Parameters(args): Parameters<ReadArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let (state, what) = (&self.state, args.what());
        if matches!(args.what, What::Commands) {
            return Ok(match state.tasks.named_commands(&self.by(), None).await {
                Ok(found) => {
                    let commands: Vec<Value> = found
                        .iter()
                        .map(|task| {
                            let machine = match &task.binding {
                                TaskBinding::Peer { peer_name, .. } => peer_name.as_str(),
                                _ => self.state.config.label.as_str(),
                            };
                            json!({
                                "name": task.label,
                                "task_id": task.id.0,
                                "state": task.state,
                                "machine": machine,
                                "command": task.goal,
                                "cwd": task.cwd,
                                "exit_code": task.exit_code,
                                "started_ms": task.created_ms,
                            })
                        })
                        .collect();
                    ok(json!({ "commands": commands }))
                }
                Err(error) => task_error(TaskError::from(error)),
            });
        }
        let Some(task_id) = args.task_id.clone() else {
            let call = lineage::Call {
                tool: "tasks.read",
                args: Vec::new(),
            };
            let own = lineage::own_task(state, &self.session, &call, None).await;
            return Ok(match own {
                Some(id) => match state.tasks.own_view(&id).await {
                    Ok(task) => CallToolResult::structured(json!({
                        "your_task": task,
                        "when_finished": "call tasks.complete with a one-line summary \
                                          (outcome blocked and the reason if you need the user)",
                    })),
                    Err(error) => task_error(error),
                },
                None => CallToolResult::structured(json!({ "your_task": null, "note": NO_TASK })),
            });
        };
        let id = TaskId(task_id);
        match state
            .tasks
            .read(state, &self.by(), &id, what, args.cursor)
            .await
        {
            Err(TaskError::NotYours) => {}
            Ok(mut read) => {
                redact_json_strings(&mut read);
                return Ok(ok(with_reminder(state, read, &id).await));
            }
            read => return reply(read),
        }
        // Not one it created: the task this session works on, if it is that.
        let what_text = match args.what {
            What::Summary | What::Commands => "summary",
            What::Timeline => "timeline",
        };
        let call = lineage::Call {
            tool: "tasks.read",
            args: vec![("what", what_text), ("task_id", &id.0)],
        };
        match lineage::own_task(state, &self.session, &call, Some(&id)).await {
            Some(own) => match state.tasks.read_own(state, &own, what, args.cursor).await {
                Ok(mut val) => {
                    redact_json_strings(&mut val);
                    Ok(ok(val))
                }
                Err(error) => Ok(task_error(error)),
            },
            None => Ok(task_error(TaskError::NotFound)),
        }
    }

    #[tool(
        name = "tasks.complete",
        description = "Report your active Muqun task finished (outcome \"done\") or blocked on the user (\"blocked\") with a one-line summary. Ignore if it returns task_not_found."
    )]
    async fn tasks_complete(
        &self,
        Parameters(args): Parameters<CompleteArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        if !matches!(summary_line(&args.summary), Ok(Some(_))) {
            return Ok(task_error(TaskError::InvalidSummary));
        }
        let mut call = lineage::Call {
            tool: "tasks.complete",
            args: vec![("summary", &args.summary)],
        };
        if let Some(id) = &args.task_id {
            call.args.push(("task_id", id));
        }
        let wanted = args.task_id.clone().map(TaskId);
        let own = lineage::own_task(&self.state, &self.session, &call, wanted.as_ref()).await;
        let Some(id) = own else {
            return Ok(fail(
                "task_not_found",
                "No open task of this session was found: this session is not working on a \
                 Muqun task. Do not call tasks.complete again and print no marker.",
            ));
        };
        reply(
            self.state
                .tasks
                .complete(&id, &args.summary, args.outcome)
                .await,
        )
    }

    #[tool(
        name = "tasks.cancel",
        description = "Interrupt a task you created, by task_id or (a command started with exec.run name) by name. A command gets Ctrl-C."
    )]
    async fn tasks_cancel(
        &self,
        Parameters(args): Parameters<CancelArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let task_id = match args.name.as_deref() {
            Some(name) => match self.named(name).await {
                Ok(id) => id,
                Err(refused) => return Ok(refused),
            },
            None if args.task_id.trim().is_empty() => {
                return Ok(invalid("either task_id or name must be provided"))
            }
            None => args.task_id.clone(),
        };
        let id = TaskId(task_id.clone());
        let call = lineage::Call {
            tool: "tasks.cancel",
            args: vec![("task_id", &task_id)],
        };
        // Judged before the cancel ends the call: the session making it.
        let caller = lineage::caller_session(&self.state, &self.session, &call).await;
        let cancelled = self.state.tasks.cancel(&self.state, &self.by(), &id).await;
        // The session that would be told cancelled it itself: not told back.
        // Another session under the same token is not that parent.
        if let (Ok(view), Some(caller)) = (&cancelled, caller) {
            if self.state.tasks.notice_of(&id).await.as_ref() == Some(&caller) {
                self.state.tasks.told(&id, view.state).await;
            }
        }
        reply(cancelled)
    }

    #[tool(
        name = "skills.read",
        description = "List or read Muqun orchestration playbooks on demand (fallback for clients without MCP Skills/Resources)."
    )]
    async fn skills_read(
        &self,
        Parameters(args): Parameters<SkillReadArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let Some(name) = args
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            let mut catalog = super::skills::skills_catalog_json();
            let caller = super::hub::resolve_caller_scope(&self.state, &self.session, None).await;
            let hub_skills = self.state.mcp_hub.cached_skills(caller);
            if !hub_skills.is_empty() {
                catalog["upstream_skills"] = json!(hub_skills);
            }
            return Ok(ok(catalog));
        };
        if let Some(skill) = super::skills::find_skill(name) {
            return Ok(ok(json!({
                "uri": skill.uri(),
                "name": skill.name,
                "namespace": skill.namespace,
                "title": skill.title,
                "content": skill.skill_md_text(),
            })));
        }
        if let Some((server, skill_name)) = super::hub::parse_hub_skill_ref(name) {
            let caller = super::hub::resolve_caller_scope(&self.state, &self.session, None).await;
            return Ok(
                match self
                    .state
                    .mcp_hub
                    .read_upstream_skill(caller, server, skill_name)
                    .await
                {
                    Ok(body) => ok(body),
                    Err(super::hub::HubCallError::ScopeDenied { server, scope }) => fail(
                        "scope_denied",
                        &format!("Upstream MCP server '{server}' is restricted ({scope:?})."),
                    ),
                    Err(super::hub::HubCallError::Disabled(id)) => fail(
                        "upstream_disabled",
                        &format!("Upstream MCP server '{id}' is disabled."),
                    ),
                    Err(super::hub::HubCallError::UpstreamFailed(msg)) => {
                        fail("upstream_failed", &msg)
                    }
                    Err(_) => fail(
                        "skill_not_found",
                        &format!("Unknown skill '{name}'. Call skills.read without arguments to list available playbooks."),
                    ),
                },
            );
        }
        Ok(fail(
            "skill_not_found",
            &format!("Unknown skill '{name}'. Call skills.read without arguments to list available playbooks."),
        ))
    }

    #[tool(
        name = "hub.search_tools",
        description = "Search external MCP tools registered in Muqun's unified MCP Hub. Returns compact summaries by default; pass detail=\"schema\" to inspect inputSchema before calling hub.call_tool."
    )]
    async fn hub_search_tools(
        &self,
        Parameters(args): Parameters<HubSearchToolsArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let caller = super::hub::resolve_caller_scope(&self.state, &self.session, None).await;
        let include_schema = args
            .detail
            .as_deref()
            .is_some_and(|d| d.trim().eq_ignore_ascii_case("schema"));
        let limit = args.limit.unwrap_or(20).clamp(1, 50) as usize;
        let result = self
            .state
            .mcp_hub
            .search_tools(
                caller,
                args.query.as_deref(),
                args.server.as_deref(),
                include_schema,
                limit,
            )
            .await;
        Ok(ok(result))
    }

    #[tool(
        name = "hub.call_tool",
        description = "Call a tool on an external MCP server registered in Muqun's unified MCP Hub (discover server/tool names via hub.search_tools first). Subject to scope isolation and secret redaction."
    )]
    async fn hub_call_tool(
        &self,
        Parameters(args): Parameters<HubCallToolArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let server = args.server.trim();
        let tool = args.tool.trim();
        if server.is_empty() || tool.is_empty() {
            return Ok(invalid("server and tool must be non-empty"));
        }
        let call = lineage::Call {
            tool: "hub.call_tool",
            args: vec![("server", server), ("tool", tool)],
        };
        let caller =
            super::hub::resolve_caller_scope(&self.state, &self.session, Some(&call)).await;
        match self
            .state
            .mcp_hub
            .call_tool(caller, server, tool, args.arguments.unwrap_or_else(|| json!({})))
            .await
        {
            Ok(result) => Ok(ok(result)),
            Err(super::hub::HubCallError::NotFound(id)) => Ok(fail(
                "upstream_not_found",
                &format!("No upstream MCP server '{id}' is registered. Call hub.search_tools to list available servers."),
            )),
            Err(super::hub::HubCallError::Disabled(id)) => Ok(fail(
                "upstream_disabled",
                &format!("Upstream MCP server '{id}' is currently disabled."),
            )),
            Err(super::hub::HubCallError::ScopeDenied { server, scope }) => Ok(fail(
                "scope_denied",
                &format!("Upstream MCP server '{server}' is restricted ({scope:?}) and cannot be called from this session."),
            )),
            Err(super::hub::HubCallError::ToolDenied { server, tool }) => Ok(fail(
                "tool_denied",
                &format!("Tool '{tool}' on upstream MCP server '{server}' is blocked by tool ACL policy."),
            )),
            Err(super::hub::HubCallError::UpstreamFailed(msg)) => {
                Ok(fail("upstream_failed", &msg))
            }
        }
    }
}

fn redact_json_strings(value: &mut Value) {
    match value {
        Value::String(text) => {
            let (clean, redacted) = super::reducer::redact_secrets(text);
            if redacted {
                *text = clean;
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_json_strings(item);
            }
        }
        Value::Object(map) => {
            for (_, v) in map.iter_mut() {
                redact_json_strings(v);
            }
        }
        _ => {}
    }
}

fn iso8601_utc(ms: u64) -> String {
    let total_secs = ms / 1000;
    let millis = ms % 1000;
    let days = (total_secs / 86_400) as i64;
    let secs_of_day = total_secs % 86_400;
    let hour = secs_of_day / 3600;
    let min = (secs_of_day % 3600) / 60;
    let sec = secs_of_day % 60;
    // Howard Hinnant's civil_from_days algorithm (Unix epoch 1970-01-01).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}.{millis:03}Z")
}

fn task_to_mcp_detailed(task: &crate::tasks::domain::Task) -> DetailedTask {
    use crate::tasks::domain::TaskState;
    let (summary, _) = super::reducer::redact_secrets(task.summary.as_deref().unwrap_or(""));
    let summary_opt = (!summary.is_empty()).then_some(summary.clone());
    let mut base = McpTask::new(
        task.id.0.clone(),
        TaskStatus::Working,
        iso8601_utc(task.created_ms),
        iso8601_utc(task.updated_ms),
    )
    .with_poll_interval_ms(2000);
    if let Some(msg) = summary_opt.clone() {
        base = base.with_status_message(msg);
    }
    let payload = match task.state {
        TaskState::Queued | TaskState::Dispatching | TaskState::Working => TaskPayload::Working,
        TaskState::Waiting => {
            // Surface waiting status cleanly without fabricating unrequested Elicitation IDs.
            base = base.with_status_message(
                summary_opt.unwrap_or_else(|| "Task is waiting for user input".into()),
            );
            TaskPayload::Working
        }
        TaskState::Done | TaskState::IdleUnconfirmed => {
            let mut obj = JsonObject::new();
            obj.insert("task_id".into(), json!(task.id.0));
            obj.insert("state".into(), json!(task.state));
            if let Some(s) = summary_opt {
                obj.insert("summary".into(), json!(s));
            }
            if let Some(code) = task.exit_code {
                obj.insert("exit_code".into(), json!(code));
            }
            TaskPayload::Completed { result: obj }
        }
        TaskState::Failed => {
            let mut err = JsonObject::new();
            err.insert("code".into(), json!(-32000));
            err.insert(
                "message".into(),
                json!(summary_opt.unwrap_or_else(|| "Task failed".into())),
            );
            TaskPayload::Failed { error: err }
        }
        TaskState::Cancelled => TaskPayload::Cancelled,
    };
    DetailedTask::new(base, payload)
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for MuqunMcp {
    fn get_info(&self) -> ServerConfig {
        let capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_resources()
            .enable_skills_with_directory_read()
            .enable_tasks()
            .build();
        ServerConfig::new(capabilities)
            .with_server_info(Implementation::new(
                "muqun-gateway",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(if self.task_session {
                let text = TASK_SESSION_INSTRUCTIONS.to_owned();
                if self.underscore_tool_names {
                    rewrite_tool_names_to_underscore(&text)
                } else {
                    text
                }
            } else {
                instructions_for(
                    self.in_task,
                    self.fleet.as_deref(),
                    self.underscore_tool_names,
                )
            })
    }

    async fn call_tool(
        &self,
        mut request: rmcp::model::CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::CallToolResponse, ErrorData> {
        if !self.tool_router.map.contains_key(request.name.as_ref()) {
            if let Some(canonical) = canonical_tool_name(request.name.as_ref()) {
                request.name = std::borrow::Cow::Borrowed(canonical);
            }
        }
        if !self.permits(request.name.as_ref()) {
            return Ok(fail(
                "not_permitted",
                "This session was started for a task another computer sent; it can read and \
                 complete its own task only (tasks.read, tasks.complete).",
            )
            .into());
        }
        let tcc = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
        self.tool_router.call(tcc).await
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::ListToolsResult, ErrorData> {
        let supports_cache_hints = context
            .protocol_version()
            .is_some_and(|version| version >= rmcp::model::ProtocolVersion::V_2026_07_28);
        let tools = self
            .tool_router
            .list_all()
            .into_iter()
            .filter(|tool| self.permits(tool.name.as_ref()))
            .map(|tool| self.format_tool(tool))
            .collect();
        Ok(rmcp::model::ListToolsResult {
            result_type: Some(rmcp::model::ResultType::COMPLETE),
            tools,
            meta: None,
            next_cursor: None,
            ttl_ms: supports_cache_hints.then_some(0),
            cache_scope: supports_cache_hints.then_some(rmcp::model::CacheScope::Private),
        })
    }

    fn get_tool(&self, name: &str) -> Option<rmcp::model::Tool> {
        let lookup = canonical_tool_name(name).unwrap_or(name);
        self.tool_router
            .get(lookup)
            .filter(|_| self.permits(lookup))
            .cloned()
            .map(|tool| self.format_tool(tool))
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        Ok(super::skills::list_resources())
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        if let Some((server, skill_name)) = super::hub::parse_hub_skill_ref(&request.uri) {
            let caller = super::hub::resolve_caller_scope(&self.state, &self.session, None).await;
            let body = self
                .state
                .mcp_hub
                .read_upstream_skill(caller, server, skill_name)
                .await
                .map_err(|err| match err {
                    super::hub::HubCallError::ScopeDenied { .. } => {
                        ErrorData::invalid_params("upstream skill access denied by scope", None)
                    }
                    super::hub::HubCallError::NotFound(_)
                    | super::hub::HubCallError::Disabled(_) => ErrorData::resource_not_found(
                        format!("resource not found: {}", request.uri),
                        None,
                    ),
                    _ => ErrorData::internal_error("failed to read upstream skill", None),
                })?;
            let text = body["content"].as_str().unwrap_or_default().to_owned();
            return Ok(ReadResourceResponse::Complete(
                rmcp::model::ReadResourceResult::new(vec![
                    rmcp::model::ResourceContents::TextResourceContents {
                        uri: request.uri,
                        mime_type: Some("text/markdown".into()),
                        text,
                        meta: None,
                    },
                ]),
            ));
        }
        super::skills::read_resource(&request.uri)
    }

    async fn read_resource_directory(
        &self,
        request: ReadResourceDirectoryRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceDirectoryResult, ErrorData> {
        super::skills::read_resource_directory(&request.uri)
    }

    async fn list_skills(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListSkillsResult, ErrorData> {
        Ok(super::skills::list_skills())
    }

    async fn get_skill(
        &self,
        request: GetSkillRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetSkillResult, ErrorData> {
        super::skills::get_skill(&request.uri)
    }

    async fn get_task(
        &self,
        request: GetTaskParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetTaskResult, ErrorData> {
        let id = TaskId(request.task_id);
        // A task-session token owns no task (it cannot start one).
        if self.task_session {
            return Err(ErrorData::resource_not_found(
                format!("task not found: {}", id.0),
                None,
            ));
        }
        let task = self.state.tasks.owned(&self.by(), &id).await.map_err(|_| {
            ErrorData::resource_not_found(format!("task not found: {}", id.0), None)
        })?;
        Ok(GetTaskResult::new(task_to_mcp_detailed(&task)))
    }

    async fn cancel_task(
        &self,
        request: CancelTaskParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<(), ErrorData> {
        let id = TaskId(request.task_id);
        if self.task_session {
            return Err(ErrorData::resource_not_found(
                format!("task not found: {}", id.0),
                None,
            ));
        }
        self.state
            .tasks
            .cancel(&self.state, &self.by(), &id)
            .await
            .map_err(|err| match err {
                TaskError::NotFound | TaskError::NotYours => {
                    ErrorData::resource_not_found(format!("task not found: {}", id.0), None)
                }
                _ => ErrorData::internal_error("cannot cancel task", None),
            })?;
        Ok(())
    }
}

/// What the server tells a caller about itself and about finishing a task:
/// plainly to one started for a task (`in_task`), conditionally to anyone
/// else, who may never have been given one.
pub(crate) fn instructions_for(
    in_task: bool,
    fleet: Option<&str>,
    underscore_tool_names: bool,
) -> String {
    let about = "Muqun Gateway on this computer. Use fleet.describe for capabilities/peers, \
                 exec.run for commands/scripts (prefer over SSH), and tasks.delegate for \
                 sub-tasks (use barrier_group for single-wakeup parallel fan-out; end your \
                 turn for long jobs). Anything that must keep running -- a dev server, a \
                 watcher, a daemon, a long build -- start with exec.run and a name (e.g. \
                 exec.run(cwd, command: \"npm run dev\", name: \"web\", ready: \"Local:\")), \
                 never in the background of your own shell tool: Muqun Gateway stops those \
                 when it restarts or updates, while an exec.run Terminal keeps running. Find \
                 it again with tasks.read(what: \"commands\"), read it with tasks.wait(name) \
                 and stop it with tasks.cancel(name). Use hub.search_tools and hub.call_tool to discover \
                 and invoke external MCP servers configured in Muqun's unified MCP Hub. \
                 Detailed playbooks are published as Skills over MCP (skill://muqun/... \
                 or skills.read). Do not restate the completion protocol in a delegated goal.";
    let finish = "call tasks.complete with a one-line summary; when blocked on the user, \
                  call it with outcome \"blocked\" and the reason; fallback if unavailable: \
                  end with MUQUN_TASK_DONE: <summary> or MUQUN_TASK_BLOCKED: <reason>. \
                  If tasks.complete answers task_not_found, ignore the task protocol and \
                  print no marker.";
    let text = if in_task {
        // First and imperative: a host may show this beside many other
        // instructions, and an agent that just stops leaves its task paused.
        let fleet = fleet.map(|fleet| format!(" {fleet}")).unwrap_or_default();
        format!(
            "IMPORTANT: Muqun started you to work on one task, given as your first \
             prompt, and the person who sent it sees it as unfinished until you report \
             back. As your last action for that task, after answering, call the muqun \
             tool tasks.complete -- {finish} {about}{fleet}"
        )
    } else {
        format!(
            "{about} If this session was started as a Muqun task -- tasks.read without a \
             task_id tells you -- then when the whole task is finished, {finish} If \
             tasks.read says this session has no task, ignore the task protocol."
        )
    };
    if underscore_tool_names {
        rewrite_tool_names_to_underscore(&text)
    } else {
        text
    }
}

/// What `tasks.read` without a task_id answers a session that has no task.
const NO_TASK: &str = "This session has no Muqun task: ignore the task protocol -- do not call \
     tasks.complete and print no marker.";

/// The task the caller of `/mcp` was started for, if it was.
async fn task_of(
    state: &AppState,
    session: &AssistantSession,
) -> Option<crate::tasks::domain::Task> {
    match &session.binding {
        crate::mcp::tokens::TokenBinding::Pane {
            session_id,
            pane_id,
        } => state.tasks.open_task_of_pane(session_id, pane_id).await,
        crate::mcp::tokens::TokenBinding::Agent { .. }
        | crate::mcp::tokens::TokenBinding::Runtime { .. } => None,
        crate::mcp::tokens::TokenBinding::Task { task_id } => {
            super::issue::task_authority(state, task_id)
                .await
                .ok()
                .flatten()
        }
    }
}

/// The line about linked computers for the caller's task, when it is one
/// the owner opened here (`tasks::service::fleet_line`).
pub(crate) async fn fleet_line(state: &AppState, session: &AssistantSession) -> Option<String> {
    let task = task_of(state, session).await?;
    crate::tasks::service::fleet_line(state, &task).await
}

/// Whether the caller of `/mcp` was started for a task: a pane-bound token
/// whose pane holds an open task. An agent-bound token is shared by every
/// session of its agent's service (task or not), so it never is: those
/// sessions get the conditional wording and ask `tasks.read`.
pub(crate) async fn started_for_task(state: &AppState, session: &AssistantSession) -> bool {
    match &session.binding {
        crate::mcp::tokens::TokenBinding::Pane {
            session_id,
            pane_id,
        } => state.tasks.open_task_in_pane(session_id, pane_id).await,
        crate::mcp::tokens::TokenBinding::Agent { .. }
        | crate::mcp::tokens::TokenBinding::Runtime { .. } => false,
        crate::mcp::tokens::TokenBinding::Task { task_id } => {
            super::issue::task_authority(state, task_id)
                .await
                .ok()
                .flatten()
                .is_some_and(|task| crate::tasks::service::OPEN_STATES.contains(&task.state))
        }
    }
}

/// `tasks.delegate` as an agent in a pane would call it, for other modules' tests.
#[cfg(test)]
pub(crate) mod tests_support {
    use super::*;
    use crate::mcp::tokens::TokenBinding;

    /// The body `exec.run(machine, command)` answers: `Ok` unless it is an error.
    pub(crate) async fn run_as(
        state: &AppState,
        machine: &str,
        command: &str,
        timeout_s: u64,
    ) -> Result<Value, Value> {
        let session = AssistantSession {
            token_id: "tok-%1".into(),
            binding: TokenBinding::Pane {
                session_id: "default".into(),
                pane_id: "%1".into(),
            },
            label: "test".into(),
            expires_ms: None,
        };
        let args = ExecRunArgs {
            cwd: "~".into(),
            command: command.into(),
            timeout_s: Some(timeout_s),
            machine: Some(machine.into()),
            name: None,
            ready: None,
        };
        let result = MuqunMcp::new(state.clone(), session)
            .exec_run(Parameters(args))
            .await
            .unwrap();
        let result = serde_json::to_value(result).unwrap();
        let body = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        if result["isError"] == true {
            Err(body)
        } else {
            Ok(body)
        }
    }

    /// The body `tasks.delegate(machine, goal)` answers: `Ok` unless it is an error.
    pub(crate) async fn delegate_as(
        state: &AppState,
        machine: &str,
        goal: &str,
    ) -> Result<Value, Value> {
        let session = AssistantSession {
            token_id: "tok-%1".into(),
            binding: TokenBinding::Pane {
                session_id: "default".into(),
                pane_id: "%1".into(),
            },
            label: "test".into(),
            expires_ms: None,
        };
        let args = DelegateArgs {
            goal: goal.into(),
            cwd: None,
            agent_id: None,
            mode: None,
            model: None,
            variant: None,
            machine: Some(machine.into()),
            terminal: None,
            reuse_task_id: None,
            barrier_group: None,
        };
        let result = MuqunMcp::new(state.clone(), session)
            .tasks_delegate(Parameters(args))
            .await
            .unwrap();
        let result = serde_json::to_value(result).unwrap();
        let body = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        if result["isError"] == true {
            Err(body)
        } else {
            Ok(body)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::domain::{AgentPart, TimelineItem, TimelineRole};
    use crate::mcp::tokens::TokenBinding;
    use crate::test_support::{output_state, test_state, FakeAgent, FakeHerdr};

    const ASID: &str = "opencode_new";

    fn session(pane_id: &str) -> AssistantSession {
        AssistantSession {
            token_id: format!("tok-{pane_id}"),
            binding: TokenBinding::Pane {
                session_id: "default".into(),
                pane_id: pane_id.into(),
            },
            label: "test".into(),
            expires_ms: None,
        }
    }

    /// The one JSON text block of `result`, its body, and whether it is an error.
    fn answer(result: Result<CallToolResult, ErrorData>) -> (bool, String, Value) {
        let result = serde_json::to_value(result.unwrap()).unwrap();
        let content = result["content"].as_array().unwrap();
        assert_eq!(content.len(), 1, "{result}");
        let text = content[0]["text"].as_str().unwrap().to_owned();
        let body = serde_json::from_str(&text).unwrap();
        (result["isError"] == true, text, body)
    }

    fn assistant_text(seq: u64, text: String) -> TimelineItem {
        TimelineItem {
            id: format!("part-{seq}"),
            message_id: "m1".into(),
            role: TimelineRole::Assistant,
            part: AgentPart::Text { text },
            seq,
            updated_ms: 0,
            ordinal: seq as _,
            attachments: None,
            image_assets: None,
            generation: None,
            origin: None,
        }
    }

    /// Attach an OpenCode fake whose new session exists, and delegate a task
    /// to it as `mcp`.
    async fn delegated(agent: FakeAgent, mcp: &MuqunMcp) -> String {
        mcp.state
            .agent_runtime
            .attach_for_test(agent.with_sessions(&[(ASID, 1)]).manager())
            .await;
        let args = DelegateArgs {
            goal: "fix the build".into(),
            cwd: None,
            agent_id: None,
            mode: None,
            model: None,
            variant: None,
            machine: None,
            terminal: None,
            reuse_task_id: None,
            barrier_group: None,
        };
        let (error, _, body) = answer(mcp.tasks_delegate(Parameters(args)).await);
        assert!(!error, "{body}");
        body["task_id"].as_str().unwrap().to_owned()
    }

    #[tokio::test]
    async fn exec_run_returns_a_handle_after_timeout() {
        let herdr = FakeHerdr::start(vec!["$ "]);
        let mcp = MuqunMcp::new(output_state(&herdr), session("%1"));
        let args = ExecRunArgs {
            cwd: std::env::temp_dir().to_string_lossy().into_owned(),
            command: "sleep 60".into(),
            timeout_s: Some(1),
            machine: None,
            name: None,
            ready: None,
        };
        let (error, _, body) = answer(mcp.exec_run(Parameters(args)).await);
        assert!(!error, "{body}");
        assert_eq!(body["state"], "working", "{body}");
        assert!(body["task_id"].as_str().unwrap().starts_with("t_"));
        assert_eq!(body["exit_code"], Value::Null);
        assert_eq!(
            body["pane"],
            json!({ "session_id": "default", "pane_id": "w1:p9" })
        );
    }

    #[tokio::test]
    async fn the_timeline_of_a_command_is_an_invalid_argument() {
        let herdr = FakeHerdr::start(vec!["$ "]);
        let mcp = MuqunMcp::new(output_state(&herdr), session("%1"));
        let args = ExecRunArgs {
            cwd: std::env::temp_dir().to_string_lossy().into_owned(),
            command: "sleep 60".into(),
            timeout_s: Some(1),
            machine: None,
            name: None,
            ready: None,
        };
        let (_, _, run) = answer(mcp.exec_run(Parameters(args)).await);
        let args = ReadArgs {
            task_id: Some(run["task_id"].as_str().unwrap().into()),
            what: What::Timeline,
            cursor: None,
        };
        let (error, _, body) = answer(mcp.tasks_read(Parameters(args)).await);
        assert!(error);
        assert_eq!(body["error"], "invalid_arguments", "{body}");
    }

    #[tokio::test]
    async fn tasks_read_of_someone_elses_task_says_not_found() {
        let owner = MuqunMcp::new(test_state("admin", Vec::new()), session("%1"));
        let id = delegated(FakeAgent::new("opencode"), &owner).await;
        let other = MuqunMcp::new(owner.state.clone(), session("%2"));
        let args = ReadArgs {
            task_id: Some(id),
            what: What::Summary,
            cursor: None,
        };
        let (error, _, body) = answer(other.tasks_read(Parameters(args)).await);
        assert!(error);
        assert_eq!(body["error"], "task_not_found", "{body}");
        assert!(body["message"].is_string());
    }

    #[tokio::test]
    async fn a_session_without_a_task_is_told_to_ignore_the_protocol() {
        // No task in this pane: tasks.read says so plainly, and
        // tasks.complete answers not found without asking for a marker.
        let mcp = MuqunMcp::new(test_state("admin", Vec::new()), session("%9"));
        let args = ReadArgs {
            task_id: None,
            what: What::Summary,
            cursor: None,
        };
        let (error, _, body) = answer(mcp.tasks_read(Parameters(args)).await);
        assert!(!error, "{body}");
        assert!(
            body["your_task"].is_null() && body["note"] == NO_TASK,
            "{body}"
        );
        let args = CompleteArgs {
            summary: "done".into(),
            outcome: Outcome::Done,
            task_id: None,
        };
        let (error, _, body) = answer(mcp.tasks_complete(Parameters(args)).await);
        assert!(error);
        assert_eq!(body["error"], "task_not_found", "{body}");
        assert!(!body["message"]
            .as_str()
            .unwrap()
            .contains("MUQUN_TASK_DONE:"));
    }

    /// A legacy shared credential cannot turn observed task attribution into
    /// authorization to start another session with owner-level credentials.
    #[tokio::test]
    async fn a_delegation_from_a_tracked_agent_session_names_its_parent() {
        let state = test_state("admin", Vec::new());
        let call = serde_json::from_value(json!({
            "id": "c1", "name": "muqun_tasks_delegate", "input": { "goal": "sub goal" },
            "state": "running", "status": "running"
        }))
        .unwrap();
        let mut item = assistant_text(1, String::new());
        item.part = AgentPart::Tool(call);
        let mut agent = FakeAgent::new("opencode").with_sessions(&[(ASID, 1)]);
        agent.session_timelines.insert(ASID.into(), vec![item]);
        state.agent_runtime.attach_for_test(agent.manager()).await;
        let agent_token = AssistantSession {
            token_id: "tok".into(),
            binding: TokenBinding::Agent {
                agent_id: "opencode".into(),
            },
            label: "opencode".into(),
            expires_ms: None,
        };
        let device = crate::tasks::domain::Requested {
            forwarding: crate::tasks::domain::ForwardingContext::Unknown,
            by: crate::tasks::domain::TaskPrincipal {
                kind: crate::tasks::domain::PrincipalKind::Device,
                id: "d1".into(),
            },
            origin: crate::tasks::domain::TaskOrigin::Device,
            parent: None,
            name: Some("phone".into()),
            server_id: None,
        };
        let goal = DelegateArgs {
            goal: "parent goal".into(),
            cwd: None,
            agent_id: None,
            mode: None,
            model: None,
            variant: None,
            machine: None,
            terminal: None,
            reuse_task_id: None,
            barrier_group: None,
        }
        .request("srv-coding", "coding", &[])
        .unwrap();
        let parent = state.tasks.delegate(&state, device, goal).await.unwrap();

        let mcp = MuqunMcp::new(state, agent_token);
        let args = DelegateArgs {
            goal: "sub goal".into(),
            cwd: None,
            agent_id: None,
            mode: None,
            model: None,
            variant: None,
            machine: None,
            terminal: None,
            reuse_task_id: None,
            barrier_group: None,
        };
        let (error, _, body) = answer(mcp.tasks_delegate(Parameters(args)).await);
        assert!(error, "{body}");
        assert_eq!(body["error"], "delegation_scope_unsupported");
        assert!(!parent.task_id.is_empty());
    }

    /// An agent learns the linked computers from fleet.describe and
    /// fleet.list, answered at once from what this gateway last heard (a
    /// peer not checked lately is `null` until a check in the background
    /// answers), and, from its own task, which of them the user named.
    #[tokio::test]
    async fn an_agent_sees_the_linked_computers_and_the_ones_the_user_named() {
        use crate::fleet::peers::Peer;
        use crate::tasks::domain::{PrincipalKind, Task, TaskKind, TaskOrigin, TaskState};

        let herdr = FakeHerdr::start(vec!["$ "]);
        let state = output_state(&herdr);
        let now = crate::tasks::domain::now_ms();
        let manifest = json!({
            "machineId": "srv-mini", "label": "mini", "os": "macos", "suitableFor": ["ios-build"],
            "tasks": { "active": 2, "waiting": 0 },
            "agents": [{ "id": "opencode", "kind": "opencode", "status": "connected", "modes": [], "modelCount": 3 }],
        });
        // old answers a ping but has no manifest to give (an older gateway);
        // slow takes connections and never answers.
        let old = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let old_url = format!("http://{}", old.local_addr().unwrap());
        let router = axum::Router::new()
            .route(
                "/api/tasks",
                axum::routing::get(|| async { axum::Json(json!({ "tasks": [] })) }),
            )
            .route(
                "/api/capabilities",
                axum::routing::get(|| async { axum::Json(json!({ "capabilities": [] })) }),
            );
        tokio::spawn(async move { axum::serve(old, router).await });
        let slow = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let slow_url = format!("http://{}", slow.local_addr().unwrap());
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = slow.accept().await {
                held.push(socket);
            }
        });
        // nas never answered: nothing is known of it yet; pinged, 127.0.0.1:9 refuses at once.
        let refused = "http://127.0.0.1:9".to_owned();
        // gone answered invalid_token last: not offline, unauthorized.
        for (id, name, seen, url, unauthorized) in [
            ("srv-mini", "mini", Some(now), &refused, false),
            ("srv-nas", "nas", None, &refused, false),
            ("srv-old", "old", None, &old_url, false),
            ("srv-slow", "slow", None, &slow_url, false),
            ("srv-gone", "gone", Some(now), &refused, true),
        ] {
            state
                .peers
                .store_for_test(Peer {
                    peer_id: format!("peer-{name}"),
                    server_id: id.into(),
                    name: name.into(),
                    url: url.clone(),
                    token: "t".into(),
                    device_id: "d".into(),
                    transport_key: None,
                    transport_min_version: 1,
                    added_ms: 0,
                    last_seen_ms: seen,
                    capabilities: vec!["fleet_peers".into()],
                    manifest: seen.map(|_| manifest.clone()),
                    unauthorized,
                })
                .await;
        }
        let mcp = MuqunMcp::new(state.clone(), session("%1"));

        let describe = |machine: Option<&str>| {
            let machine = machine.map(str::to_owned);
            let mcp = mcp.clone();
            async move {
                answer(
                    mcp.fleet_describe(Parameters(DescribeArgs { machine }))
                        .await,
                )
            }
        };
        let (error, _, body) = describe(None).await;
        assert!(!error, "{body}");
        let peers: Vec<_> = body["peers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|peer| {
                (
                    peer["name"].clone(),
                    peer["reachable"].clone(),
                    peer["suitableFor"].clone(),
                )
            })
            .collect();
        assert_eq!(
            peers,
            [
                (json!("gone"), json!(false), json!(["ios-build"])),
                (json!("mini"), json!(true), json!(["ios-build"])),
                (json!("nas"), Value::Null, json!([])),
                (json!("old"), Value::Null, json!([])),
                (json!("slow"), Value::Null, json!([])),
            ]
        );
        assert_eq!(body["peers"][0]["unauthorized"], true);
        assert_eq!(body["peers"][0]["agents"][0]["id"], "opencode");

        for (machine, expected) in [
            ("MINI", Ok("srv-mini")),
            ("srv-mini", Ok("srv-mini")),
            ("nas", Err("machine_unreachable")),
            ("printer", Err("machine_unknown")),
            ("old", Err("manifest_unavailable")),
        ] {
            let (error, _, body) = describe(Some(machine)).await;
            match expected {
                Ok(id) => assert_eq!(
                    (error, body["machineId"].as_str()),
                    (false, Some(id)),
                    "{machine}: {body}"
                ),
                Err(code) => assert_eq!(
                    (error, body["error"].as_str()),
                    (true, Some(code)),
                    "{machine}: {body}"
                ),
            }
        }

        // slow's check runs in the background (3 s): it holds up nothing.
        let started = std::time::Instant::now();
        let (_, _, listed) = answer(mcp.fleet_list().await);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
        let machines: Vec<_> = listed["machines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| {
                (
                    m["label"].clone(),
                    m["online"].clone(),
                    m["state"].clone(),
                    m["tasksActive"].clone(),
                )
            })
            .collect();
        assert_eq!(machines[0].2, json!("online"), "this computer");
        assert_eq!(
            machines[1..],
            [
                // Told apart from an offline one: it is there, refusing.
                (json!("gone"), json!(false), json!("unauthorized"), json!(2)),
                (json!("mini"), json!(true), json!("online"), json!(2)),
                (json!("nas"), json!(false), json!("offline"), json!(0)),
                (json!("old"), json!(true), json!("online"), json!(0)),
                (json!("slow"), Value::Null, json!("unknown"), json!(0)),
            ]
        );

        // The phone opened a task naming mini; the agent in its pane reads it
        // without knowing its id. Another pane's agent finds no task of its own.
        let task = Task {
            id: TaskId::new(),
            kind: TaskKind::Delegation,
            goal: "fix the build".into(),
            cwd: None,
            binding: TaskBinding::Pane {
                session_id: "default".into(),
                pane_id: "%1".into(),
                tab_id: None,
                shell_pid: None,
                agent_id: Some("claude".into()),
                agent_job: None,
                model: None,
                variant: None,
                agent_session_id: None,
            },
            state: TaskState::Working,
            summary: None,
            exit_code: None,
            created_by: TaskPrincipal {
                kind: PrincipalKind::Device,
                id: "d1".into(),
            },
            created_ms: now,
            updated_ms: now,
            seq: 0,
            parent: None,
            origin: TaskOrigin::Device,
            label: None,
            requester_name: Some("phone".into()),
            session_title: None,
            mentions: vec!["mini".into()],
            client_ref: None,
            requester_server_id: None,
            reopened_ms: None,
            reopen_count: 0,
        };
        let id = state.tasks.insert_for_test(&task).await;
        for (pane, task_id, expected) in [
            ("%1", None, Ok(json!(["mini"]))),
            ("%1", Some(id.0.clone()), Ok(json!(["mini"]))),
            ("%2", Some(id.0.clone()), Err("task_not_found")),
        ] {
            let mcp = MuqunMcp::new(state.clone(), session(pane));
            let args = ReadArgs {
                task_id: task_id.clone(),
                what: What::Summary,
                cursor: None,
            };
            let (error, _, body) = answer(mcp.tasks_read(Parameters(args)).await);
            match expected {
                // Without a task_id the answer is `{your_task, when_finished}`.
                Ok(mentions) => assert_eq!(
                    (
                        error,
                        match task_id {
                            None => &body["your_task"]["mentions"],
                            Some(_) => &body["mentions"],
                        }
                    ),
                    (false, &mentions),
                    "{pane} {task_id:?}: {body}"
                ),
                Err(code) => assert_eq!(
                    (error, body["error"].as_str()),
                    (true, Some(code)),
                    "{pane}: {body}"
                ),
            }
        }
    }

    #[tokio::test]
    async fn output_is_clipped_at_16_kib() {
        let mcp = MuqunMcp::new(test_state("admin", Vec::new()), session("%1"));
        // 40 KiB of one assistant message, in 2 KiB parts.
        let timeline = (1..=20)
            .map(|seq| assistant_text(seq, format!("{seq}:{}", "x".repeat(2048))))
            .collect();
        let id = delegated(FakeAgent::new("opencode").with_timeline(timeline), &mcp).await;
        let args = ReadArgs {
            task_id: Some(id),
            what: What::Timeline,
            cursor: None,
        };
        let (error, text, body) = answer(mcp.tasks_read(Parameters(args)).await);
        assert!(!error, "{body}");
        assert_eq!(body["truncated"], true);
        assert!(text.len() <= MAX_RESULT_BYTES, "{} bytes", text.len());
        assert_eq!(body["cursor"], 20);
        // The newest items are the ones kept.
        let items = body["items"].as_array().unwrap();
        assert!(items.len() < 20);
        assert!(items.last().unwrap()["text"]
            .as_str()
            .unwrap()
            .starts_with("…"));
    }

    /// A manifest with thousands of models (OpenCode's catalog) still answers.
    #[tokio::test]
    async fn fleet_describe_answers_under_16_kib_with_a_3000_model_catalog() {
        let mut agent = FakeAgent::new("opencode");
        agent.catalog.models = (0..3000)
            .map(|i| {
                let model = json!({ "id": format!("model-{i}"), "name": format!("Model {i}"), "provider_id": "p" });
                serde_json::from_value(model).unwrap()
            })
            .collect();
        agent.catalog.modes = ["build", "plan"]
            .iter()
            .map(|id| serde_json::from_value(json!({ "id": id, "name": id })).unwrap())
            .collect();
        let mut state = test_state("admin", Vec::new());
        state.agent_runtime = crate::agents::AgentRuntime::with_configs(
            crate::agents::runtime::OpencodeConfig {
                enabled: true,
                autostart: false,
                binary: None,
            },
            Default::default(),
            Default::default(),
            None,
        );
        state.agent_runtime.attach_for_test(agent.manager()).await;
        let mcp = MuqunMcp::new(state, session("%1"));
        let full = mcp.state.fleet.manifest(&mcp.state).await;
        let models: usize = full.agents.iter().map(|a| a.models.len()).sum();
        assert_eq!(models, 3000, "the fake catalog reaches the manifest");
        assert!(json!(full).to_string().len() > MAX_RESULT_BYTES);

        let args = DescribeArgs { machine: None };
        let (error, text, body) = answer(mcp.fleet_describe(Parameters(args)).await);
        assert!(!error, "{body}");
        assert!(text.len() < MAX_RESULT_BYTES, "{} bytes", text.len());
        let opencode = body["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|agent| agent["id"] == "opencode")
            .unwrap();
        assert_eq!(opencode["modelCount"], 3000, "{opencode}");
        assert_eq!(opencode["modes"], json!(["build", "plan"]));
        let listed_models = opencode["models"].as_array().expect("top models summary");
        assert_eq!(listed_models.len(), 10, "{opencode}");
        assert_eq!(listed_models[0], "p/model-0");
    }

    #[test]
    fn waits_and_delegations_are_checked_before_anything_runs() {
        for (asked, slice) in [(None, 30), (Some(600), 45), (Some(0), 1)] {
            assert_eq!(wait_slice(asked), Duration::from_secs(slice), "{asked:?}");
        }
        let long = "v".repeat(257);
        // (arguments, the variant the request carries; `None` when refused)
        for (args, variant) in [
            (
                json!({ "goal": "g", "model": "openai/gpt-6", "variant": "high", "later": true }),
                Some(Some("high")),
            ),
            (json!({ "goal": "g" }), Some(None)),
            (json!({ "goal": "g", "model": "m", "variant": "" }), None),
            (json!({ "goal": "g", "model": "m", "variant": "  " }), None),
            (json!({ "goal": "g", "model": "m", "variant": long }), None),
            (json!({ "goal": "g", "agent_id": "" }), None),
            (json!({ "goal": "g", "mode": long }), None),
            // A directory is checked on the computer that runs the task.
            (json!({ "goal": "g", "cwd": "~/src" }), None),
            (
                json!({ "goal": "g", "cwd": "~/src", "machine": "Coding" }),
                None,
            ),
            (
                json!({ "goal": "g", "cwd": "~/src", "machine": "mini" }),
                Some(None),
            ),
        ] {
            let parsed: DelegateArgs = serde_json::from_value(args.clone()).unwrap();
            let request = parsed.request("srv-coding", "coding", &[]).ok();
            assert_eq!(
                request.map(|request| request.variant),
                variant.map(|variant| variant.map(str::to_owned)),
                "{args}"
            );
        }
    }

    #[test]
    fn a_large_array_loses_its_tail_before_strings_are_clipped() {
        let ids: Vec<String> = (0..3000).map(|i| format!("model-{i}")).collect();
        let (error, text, body) = answer(Ok(ok(json!({ "note": "keep me", "ids": ids }))));
        assert!(!error);
        assert!(text.len() <= MAX_RESULT_BYTES);
        assert_eq!(body["truncated"], true);
        assert_eq!(body["note"], "keep me");
        let kept = body["ids"].as_array().unwrap();
        assert!(kept.len() > 1000 && kept.len() < 3000, "{}", kept.len());
        assert_eq!(kept[0], "model-0");
    }

    #[test]
    fn a_long_string_keeps_its_end_and_is_marked() {
        let long = json!({ "stdout_tail": format!("{}end", "y".repeat(40_000)) });
        let (error, text, body) = answer(Ok(ok(long)));
        assert!(!error);
        assert!(text.len() <= MAX_RESULT_BYTES);
        assert_eq!(body["truncated"], true);
        assert!(body["stdout_tail"].as_str().unwrap().ends_with("yend"));
        let (_, _, small) = answer(Ok(ok(json!({ "a": 1 }))));
        assert_eq!(small, json!({ "a": 1 }));
    }

    #[test]
    fn tool_names_keep_their_dots_in_tools_list() {
        let mut names: Vec<String> = MuqunMcp::tool_router()
            .list_all()
            .into_iter()
            .map(|tool| tool.name.to_string())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "exec.run",
                "files.present",
                "files.transfer",
                "fleet.describe",
                "fleet.list",
                "git.sync",
                "hub.call_tool",
                "hub.search_tools",
                "skills.read",
                "tasks.cancel",
                "tasks.complete",
                "tasks.delegate",
                "tasks.read",
                "tasks.send",
                "tasks.wait"
            ]
        );
        for name in &names {
            let alias = underscore_tool_name(name)
                .unwrap_or_else(|| panic!("missing underscore alias for {name}"));
            assert_eq!(canonical_tool_name(alias), Some(name.as_str()));
            let prefixed = format!("mcp_muqun_{alias}");
            assert!(
                prefixed.len() <= 64
                    && prefixed
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
                "invalid strict host tool name: {prefixed}"
            );
        }
    }

    /// Another session under the same agent token cancelling a child is not
    /// its parent: the parent session is still told.
    #[tokio::test]
    async fn a_cancel_from_another_session_is_still_told_to_the_parent() {
        use crate::agents::domain::{AgentPart, TimelineItem, TimelineRole};
        use crate::tasks::domain::{NoticeTarget, Task, TaskKind, TaskOrigin, TaskState};
        let state = test_state("admin", Vec::new());
        let child = Task {
            id: TaskId::new(),
            kind: TaskKind::Delegation,
            goal: "g".into(),
            cwd: None,
            binding: TaskBinding::None,
            state: TaskState::Working,
            summary: None,
            exit_code: None,
            created_by: crate::tasks::domain::TaskPrincipal {
                kind: crate::tasks::domain::PrincipalKind::Assistant,
                id: TokenBinding::Agent {
                    agent_id: "opencode".into(),
                }
                .owner_key(),
            },
            created_ms: crate::tasks::domain::now_ms(),
            updated_ms: crate::tasks::domain::now_ms(),
            seq: 0,
            parent: None,
            origin: TaskOrigin::Agent,
            label: None,
            requester_name: None,
            session_title: None,
            mentions: Vec::new(),
            client_ref: None,
            requester_server_id: None,
            reopened_ms: None,
            reopen_count: 0,
        };
        let id = state.tasks.insert_for_test(&child).await;
        let running: crate::agents::domain::ToolCall = serde_json::from_value(serde_json::json!({
            "id": "c1", "name": "muqun_tasks_cancel", "input": { "task_id": id.0 },
            "state": "running", "status": "running"
        }))
        .unwrap();
        let mut agent =
            FakeAgent::new("opencode").with_sessions(&[("ses_parent", 1), ("ses_other", 1)]);
        agent.session_timelines.insert(
            "ses_other".into(),
            vec![TimelineItem {
                id: "p1".into(),
                message_id: "m1".into(),
                role: TimelineRole::Assistant,
                part: AgentPart::Tool(running),
                seq: 1,
                updated_ms: 0,
                ordinal: 0,
                attachments: None,
                image_assets: None,
                generation: None,
                origin: None,
            }],
        );
        state.agent_runtime.attach_for_test(agent.manager()).await;
        let busy = crate::agents::domain::AgentDomainEvent::StatusChanged {
            asid: crate::agents::domain::AgentSessionId("ses_other".into()),
            status: crate::agents::domain::AgentSessionStatus::Busy,
            error: None,
            seq: 1,
        };
        state.tasks.follow(&state, &busy).await;
        let parent = NoticeTarget::Session {
            agent_id: "opencode".into(),
            asid: "ses_parent".into(),
        };
        state.tasks.notify(&id, &parent).await;
        let session = AssistantSession {
            token_id: "tok".into(),
            binding: TokenBinding::Agent {
                agent_id: "opencode".into(),
            },
            label: "opencode".into(),
            expires_ms: None,
        };
        let mcp = MuqunMcp::new(state.clone(), session);
        let (error, _, cancelled) = answer(
            mcp.tasks_cancel(Parameters(CancelArgs {
                task_id: id.0.clone(),
                name: None,
            }))
            .await,
        );
        assert!(!error, "{cancelled}");
        assert_eq!(
            state.tasks.pending_notices(0, 10).await.unwrap().len(),
            1,
            "the parent session is still told"
        );
    }

    /// The ACP adapter fake for [`a_native_acp_session_completes_its_own_task`]:
    /// its one prompt reports a muqun `tasks.complete` call the way
    /// `claude-agent-acp` does (`pending`, no `in_progress`) and stays open.
    const ACP_CALLER: &str = r#"#!/usr/bin/env python3
import json, sys
def send(value): print(json.dumps(value), flush=True)
for line in sys.stdin:
    message = json.loads(line)
    method = message.get('method')
    if method == 'initialize':
        send({'jsonrpc': '2.0', 'id': message['id'], 'result': {'protocolVersion': 1, 'agentCapabilities': {}, 'authMethods': []}})
    elif method == 'session/new':
        send({'jsonrpc': '2.0', 'id': message['id'], 'result': {'sessionId': '00000000-0000-4000-8000-0000000000cc'}})
    elif method == 'session/prompt':
        send({'jsonrpc': '2.0', 'method': 'session/update', 'params': {'sessionId': message['params']['sessionId'], 'update': {
            'sessionUpdate': 'tool_call', 'toolCallId': 'toolu_1', 'name': 'mcp__muqun__tasks_complete', 'kind': 'other',
            'title': 'tasks.complete', 'status': 'pending', 'rawInput': {'summary': 'Replied PONG.'}}}})
    elif 'id' in message:
        send({'jsonrpc': '2.0', 'id': message['id'], 'error': {'code': -32601, 'message': 'unsupported'}})
"#;

    /// A Home task bound to a native ACP session (Claude Code here; Cursor
    /// and Antigravity share the driver and the agent-bound token): the
    /// session's own `tasks.complete` call finds and ends that task, and a
    /// call the session is not making does not.
    #[tokio::test]
    async fn a_native_acp_session_completes_its_own_task() {
        use crate::agents::ports::agent::AgentPort;
        use crate::tasks::domain::{
            now_ms, PrincipalKind, Task, TaskBinding, TaskChange, TaskId, TaskKind, TaskOrigin,
            TaskPrincipal, TaskState,
        };
        use std::os::unix::fs::PermissionsExt;
        for (summary, completes) in [("Replied PONG.", true), ("Something else.", false)] {
            let directory =
                crate::test_state_dir().join(format!("acp-task-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&directory).unwrap();
            let fake = directory.join("fake-claude-agent-acp");
            std::fs::write(&fake, ACP_CALLER).unwrap();
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
            let cwd = directory.to_string_lossy().into_owned();
            let state = test_state("admin", Vec::new());
            let (tx, _) = tokio::sync::broadcast::channel(64);
            let (manager, driver) = crate::agents::manager::AgentManager::connect_claude(
                fake.to_string_lossy().into_owned(),
                cwd.clone(),
                None,
                tx,
            );
            state
                .agent_runtime
                .attach_for_test(std::sync::Arc::new(manager))
                .await;
            let info = driver.create_session(Some(&cwd), None, None).await.unwrap();
            let asid = info.asid.0.clone();
            let now = now_ms();
            let task = Task {
                id: TaskId::new(),
                kind: TaskKind::Delegation,
                goal: "Reply with exactly PONG".into(),
                cwd: Some(cwd.clone()),
                binding: TaskBinding::AgentSession {
                    agent_id: "claude".into(),
                    asid: asid.clone(),
                },
                state: TaskState::Queued,
                summary: None,
                exit_code: None,
                created_by: TaskPrincipal {
                    kind: PrincipalKind::Device,
                    id: "d1".into(),
                },
                created_ms: now,
                updated_ms: now,
                seq: 0,
                parent: None,
                origin: TaskOrigin::Device,
                label: None,
                requester_name: None,
                session_title: None,
                mentions: Vec::new(),
                client_ref: None,
                requester_server_id: None,
                reopened_ms: None,
                reopen_count: 0,
            };
            let id = state.tasks.insert_for_test(&task).await;
            let working = TaskChange {
                to: TaskState::Working,
                source: "test".into(),
                ..Default::default()
            };
            state.tasks.move_to(&id, working).await.unwrap();
            driver
                .send_prompt(&asid, "Reply with exactly PONG", &[], None)
                .await
                .unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while !driver
                    .get_timeline(&asid, 20)
                    .await
                    .unwrap()
                    .iter()
                    .any(|item| matches!(&item.part, AgentPart::Tool(_)))
                {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("the adapter reported its tool call");

            let token = AssistantSession {
                token_id: "tok-claude".into(),
                binding: TokenBinding::Agent {
                    agent_id: "claude".into(),
                },
                label: "claude (native sessions)".into(),
                expires_ms: None,
            };
            let args = CompleteArgs {
                summary: summary.into(),
                outcome: Outcome::Done,
                task_id: None,
            };
            let (error, _, body) = answer(
                MuqunMcp::new(state.clone(), token)
                    .tasks_complete(Parameters(args))
                    .await,
            );
            let now = state.tasks.task(&id).await.unwrap().unwrap().state;
            if completes {
                assert!(!error, "{body}");
                assert_eq!(now, TaskState::Done, "{body}");
            } else {
                assert_eq!(body["error"], "task_not_found", "{body}");
                assert_eq!(now, TaskState::Working);
            }
            driver.shutdown().await;
        }
    }

    /// A long-running command (a server) through exec.run on a real
    /// terminal: the start returns once it says it is up, with a handle; a
    /// later session of the same agent finds it by name, reads its newer
    /// output and stops it; a second start under a running name is refused.
    #[cfg(herdr_core_embedded)]
    #[tokio::test]
    async fn a_named_server_is_started_found_again_read_and_stopped() {
        use crate::terminal::backend::herdr_core::test_core::TestCore;
        let core = TestCore::start();
        let mut state = test_state("admin", Vec::new());
        state.config.sessions[0].socket_path = core.socket().to_string_lossy().into_owned();
        let token = |id: &str| AssistantSession {
            token_id: id.into(),
            binding: TokenBinding::Runtime {
                agent_id: "claude".into(),
            },
            label: "claude (native sessions)".into(),
            expires_ms: None,
        };
        let cwd = std::env::temp_dir().to_string_lossy().into_owned();
        let start = |mcp: MuqunMcp, command: &'static str| {
            let cwd = cwd.clone();
            async move {
                answer(
                    mcp.exec_run(Parameters(ExecRunArgs {
                        cwd,
                        command: command.into(),
                        timeout_s: Some(30),
                        machine: None,
                        name: Some("web".into()),
                        ready: Some("LISTENING-ON-4242".into()),
                    }))
                    .await,
                )
            }
        };
        let server = "echo booting; sleep 1; echo LISTENING-ON-4242; \
                      while true; do sleep 1; echo tick-$(date +%s); done";
        let began = std::time::Instant::now();
        let (error, _, started) = start(MuqunMcp::new(state.clone(), token("first")), server).await;
        assert!(!error, "{started}");
        assert!(
            began.elapsed() < std::time::Duration::from_secs(20),
            "returned once up"
        );
        assert_eq!(started["ready"], true, "{started}");
        assert_eq!(started["state"], "working", "{started}");
        assert_eq!(started["name"], "web");
        let task_id = started["task_id"].as_str().unwrap().to_owned();

        // A later session of the same agent: the same name is refused...
        let later = MuqunMcp::new(state.clone(), token("second"));
        let (error, _, again) = start(later.clone(), "echo second").await;
        assert!(error, "{again}");
        assert_eq!(again["error"], "name_in_use");
        assert_eq!(again["task_id"], task_id);
        // ...and found by name, its newer output readable.
        let (_, _, listed) = answer(
            later
                .tasks_read(Parameters(ReadArgs {
                    task_id: None,
                    what: What::Commands,
                    cursor: None,
                }))
                .await,
        );
        assert_eq!(listed["commands"][0]["task_id"], task_id, "{listed}");
        assert_eq!(listed["commands"][0]["state"], "working", "{listed}");
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let (error, _, peek) = answer(
            later
                .tasks_wait(Parameters(WaitArgs {
                    name: Some("web".into()),
                    task_id: None,
                    task_ids: None,
                    wait_for: None,
                    timeout_s: Some(1),
                }))
                .await,
        );
        assert!(!error, "{peek}");
        assert_eq!(peek["state"], "working", "{peek}");
        assert!(
            peek["stdout_tail"].as_str().unwrap().contains("tick-"),
            "{peek}"
        );

        // Stopped by name: the task is cancelled and the loop no longer runs.
        let (error, _, cancelled) = answer(
            later
                .tasks_cancel(Parameters(CancelArgs {
                    task_id: String::new(),
                    name: Some("web".into()),
                }))
                .await,
        );
        assert!(!error, "{cancelled}");
        assert_eq!(cancelled["state"], "cancelled", "{cancelled}");
        let task = state.tasks.task(&TaskId(task_id)).await.unwrap().unwrap();
        let TaskBinding::Pane { pane_id, .. } = &task.binding else {
            panic!("{:?}", task.binding)
        };
        let backend = crate::terminal_backend(&state.config.sessions[0]);
        let read = || async {
            backend
                .read_pane(&crate::backend::ReadPane {
                    pane_id: crate::backend::PaneId::new(pane_id.as_str()),
                    source: crate::backend::OutputSource::RecentUnwrapped,
                    format: crate::backend::OutputFormat::Text,
                    lines: 50,
                    start: None,
                    end: None,
                })
                .await
                .unwrap()
                .text
        };
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let after = read().await;
        tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
        assert_eq!(read().await, after, "no more ticks after the cancel");
        // The name is free again.
        let (error, _, restarted) = start(later, "echo LISTENING-ON-4242; sleep 30").await;
        assert!(!error, "{restarted}");
        assert_eq!(restarted["ready"], true);
    }

    #[tokio::test]
    async fn tasks_wait_batch_all_and_any_returns_compact_redacted_summary() {
        use crate::tasks::domain::{
            now_ms, PrincipalKind, Task, TaskBinding, TaskId, TaskKind, TaskOrigin, TaskPrincipal,
            TaskState,
        };
        let state = test_state("admin", Vec::new());
        let sess = session("%1");
        let owner = sess.binding.owner_key();
        let now = now_ms();
        let make_task = |goal: &str, state_val: TaskState, summary: Option<&str>| Task {
            id: TaskId::new(),
            kind: TaskKind::Delegation,
            goal: goal.into(),
            cwd: None,
            binding: TaskBinding::None,
            state: state_val,
            summary: summary.map(str::to_owned),
            exit_code: None,
            created_by: TaskPrincipal {
                kind: PrincipalKind::Assistant,
                id: owner.clone(),
            },
            created_ms: now,
            updated_ms: now,
            seq: 0,
            parent: None,
            origin: TaskOrigin::Agent,
            label: None,
            requester_name: None,
            session_title: None,
            mentions: Vec::new(),
            client_ref: None,
            requester_server_id: None,
            reopened_ms: None,
            reopen_count: 0,
        };
        let done_id = state
            .tasks
            .insert_for_test(&make_task(
                "task one",
                TaskState::Done,
                Some("Finished with token ghp_1234567890abcdefghijklmnop1234567890"),
            ))
            .await;
        let working_id = state
            .tasks
            .insert_for_test(&make_task("task two", TaskState::Working, None))
            .await;
        let mcp = MuqunMcp::new(state, sess);

        // wait_for = "any" returns immediately as soon as the done task settles.
        let (error, _, body) = answer(
            mcp.tasks_wait(Parameters(WaitArgs {
                name: None,
                task_id: None,
                task_ids: Some(vec![working_id.0.clone(), done_id.0.clone()]),
                wait_for: Some(WaitFor::Any),
                timeout_s: Some(5),
            }))
            .await,
        );
        assert!(!error, "{body}");
        assert_eq!(body["wait_for"], "any");
        assert_eq!(body["total"], 2);
        assert_eq!(body["settled_count"], 1);
        assert_eq!(body["all_settled"], false);
        let done_entry = body["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["task_id"] == done_id.0)
            .unwrap();
        let summary_str = done_entry["summary"].as_str().unwrap();
        assert!(!summary_str.contains("ghp_1234567890"), "{summary_str}");
        assert!(summary_str.contains("[REDACTED]"), "{summary_str}");

        // wait_for = "all" with two already-settled tasks returns all_settled = true.
        let (error, _, body_all) = answer(
            mcp.tasks_wait(Parameters(WaitArgs {
                name: None,
                task_id: None,
                task_ids: Some(vec![done_id.0.clone(), done_id.0.clone()]),
                wait_for: Some(WaitFor::All),
                timeout_s: Some(1),
            }))
            .await,
        );
        assert!(!error, "{body_all}");
        assert_eq!(body_all["wait_for"], "all");
        assert_eq!(body_all["total"], 1, "duplicate task_ids are deduplicated");
        assert_eq!(body_all["all_settled"], true);
    }

    #[tokio::test]
    async fn tasks_delegate_reuse_task_id_continues_warm_session() {
        let mcp = MuqunMcp::new(test_state("admin", Vec::new()), session("%1"));
        let first_id = delegated(FakeAgent::new("opencode"), &mcp).await;

        let (error, _, second) = answer(
            mcp.tasks_delegate(Parameters(DelegateArgs {
                goal: "apply the follow-up fix".into(),
                cwd: None,
                agent_id: None,
                mode: None,
                model: None,
                variant: None,
                machine: None,
                terminal: None,
                reuse_task_id: Some(first_id.clone()),
                barrier_group: None,
            }))
            .await,
        );
        assert!(!error, "{second}");
        assert_ne!(second["task_id"].as_str().unwrap(), first_id);
        assert_eq!(second["binding"]["kind"], "agent_session");
        assert_eq!(second["binding"]["asid"], ASID);
    }

    #[tokio::test]
    async fn remote_named_server_e2ee_lifecycle_and_capability_gate() {
        use crate::fleet::peers::Peer;
        use crate::tasks::domain::{TaskKind, TaskState};
        use crate::test_support::{
            named, peer_router, required_test_state, sealed, serve, test_peer_device, FakeHerdr,
        };

        // 1. Set up linked peer "mini" with transport_encryption: required (E2EE v2) and a FakeHerdr terminal.
        let mini_herdr = FakeHerdr::start(vec!["booting...\n", "booting...\nREADY-ON-MINI\n"]);
        let peer_device = sealed(test_peer_device("dev-osk", "peer-tok-e2ee"));
        let transport_key = peer_device.transport_key.clone();
        let mut mini_state = named(
            required_test_state("mini-admin", vec![peer_device]),
            "srv-mini",
            "mini",
        );
        mini_state.config.sessions = vec![mini_herdr.session()];
        let mini_url = serve(peer_router(mini_state.clone())).await;

        let osk_state = named(test_state("osk-admin", Vec::new()), "srv-osk", "osk");
        let mini_peer = Peer {
            peer_id: "peer-mini".into(),
            server_id: "srv-mini".into(),
            name: "mini".into(),
            url: mini_url,
            token: "peer-tok-e2ee".into(),
            device_id: "dev-osk".into(),
            transport_key,
            transport_min_version: crate::transport::VERSION_V2,
            added_ms: 0,
            last_seen_ms: Some(crate::tasks::domain::now_ms()),
            capabilities: vec![],
            manifest: None,
            unauthorized: false,
        };
        osk_state.peers.store_for_test(mini_peer).await;

        let token = |id: &str| AssistantSession {
            token_id: id.into(),
            binding: TokenBinding::Runtime {
                agent_id: "claude".into(),
            },
            label: "claude (native sessions)".into(),
            expires_ms: None,
        };
        let mcp = MuqunMcp::new(osk_state.clone(), token("first"));

        // Start a resident command on linked peer "mini" with name + ready.
        let (error, _, started) = answer(
            mcp.exec_run(Parameters(ExecRunArgs {
                cwd: "~".into(),
                command: "npm run dev".into(),
                timeout_s: Some(10),
                machine: Some("mini".into()),
                name: Some("remote-web".into()),
                ready: Some("READY-ON-MINI".into()),
            }))
            .await,
        );
        assert!(!error, "{started}");
        assert_eq!(started["ready"], true, "{started}");
        assert_eq!(started["state"], "working", "{started}");
        assert_eq!(started["machine"], "mini", "{started}");
        assert_eq!(started["name"], "remote-web", "{started}");
        let task_id = started["task_id"].as_str().unwrap().to_owned();

        // Both osk's and mini's task lists show the active Command task with label/title "remote-web".
        let osk_tasks = osk_state.tasks.list_for(None, None, 20).await.unwrap();
        let osk_entry = osk_tasks
            .iter()
            .find(|t| t.task_id == task_id)
            .expect("osk mirror task listed");
        assert_eq!(osk_entry.kind, TaskKind::Command);
        assert_eq!(osk_entry.state, TaskState::Working);
        assert_eq!(osk_entry.label.as_deref(), Some("remote-web"));
        assert_eq!(osk_entry.title, "remote-web");

        let mini_tasks = mini_state.tasks.list_for(None, None, 20).await.unwrap();
        let mini_entry = mini_tasks
            .iter()
            .find(|t| t.label.as_deref() == Some("remote-web"))
            .expect("mini command task listed");
        assert_eq!(mini_entry.kind, TaskKind::Command);
        assert_eq!(mini_entry.state, TaskState::Working);
        assert_eq!(mini_entry.title, "remote-web");
        let mini_task_id = mini_entry.task_id.clone();

        // 2. Starting a second exec.run with the same name while running is refused with name_in_use + task_id.
        let later = MuqunMcp::new(osk_state.clone(), token("second"));
        let (error, _, duplicate) = answer(
            later
                .exec_run(Parameters(ExecRunArgs {
                    cwd: "~".into(),
                    command: "npm run dev".into(),
                    timeout_s: Some(10),
                    machine: Some("mini".into()),
                    name: Some("remote-web".into()),
                    ready: Some("READY-ON-MINI".into()),
                }))
                .await,
        );
        assert!(error, "{duplicate}");
        assert_eq!(duplicate["error"], "name_in_use", "{duplicate}");
        assert_eq!(duplicate["task_id"], task_id, "{duplicate}");

        // 3. tasks.read(what: "commands") lists "remote-web" with machine: "mini" and state: "working".
        let (error, _, listed) = answer(
            later
                .tasks_read(Parameters(ReadArgs {
                    task_id: None,
                    what: What::Commands,
                    cursor: None,
                }))
                .await,
        );
        assert!(!error, "{listed}");
        let cmd = listed["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "remote-web")
            .expect("remote-web in tasks.read(what: commands)");
        assert_eq!(cmd["task_id"], task_id, "{cmd}");
        assert_eq!(cmd["machine"], "mini", "{cmd}");
        assert_eq!(cmd["state"], "working", "{cmd}");

        // 4. Emit new output into mini's FakeHerdr pane and read it live via tasks.wait(name, timeout_s: 1).
        mini_herdr.set_screens(vec![
            "booting...\nREADY-ON-MINI\nlive-output-from-mini-9876\n",
        ]);
        let (error, _, peek) = answer(
            later
                .tasks_wait(Parameters(WaitArgs {
                    name: Some("remote-web".into()),
                    task_id: None,
                    task_ids: None,
                    wait_for: None,
                    timeout_s: Some(1),
                }))
                .await,
        );
        assert!(!error, "{peek}");
        assert_eq!(peek["state"], "working", "{peek}");
        assert!(
            peek["stdout_tail"]
                .as_str()
                .unwrap_or_default()
                .contains("live-output-from-mini-9876"),
            "{peek}"
        );

        // 5. tasks.cancel(name: "remote-web") sends ctrl+c to mini's pane and cancels both tasks.
        let (error, _, cancelled) = answer(
            later
                .tasks_cancel(Parameters(CancelArgs {
                    task_id: String::new(),
                    name: Some("remote-web".into()),
                }))
                .await,
        );
        assert!(!error, "{cancelled}");
        assert_eq!(cancelled["state"], "cancelled", "{cancelled}");
        let ctrl_c_sent = mini_herdr.enters().iter().any(|call| {
            call["params"]["keys"]
                .as_array()
                .is_some_and(|keys| keys.iter().any(|k| k == "ctrl+c"))
        });
        assert!(
            ctrl_c_sent,
            "expected ctrl+c on mini pane: {:?}",
            mini_herdr.enters()
        );

        let osk_after = osk_state
            .tasks
            .task(&TaskId(task_id.clone()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(osk_after.state, TaskState::Cancelled);
        let mini_after = mini_state
            .tasks
            .task(&TaskId(mini_task_id))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(mini_after.state, TaskState::Cancelled);

        // Starting "remote-web" again on mini is now allowed.
        let (error, _, restarted) = answer(
            later
                .exec_run(Parameters(ExecRunArgs {
                    cwd: "~".into(),
                    command: "npm run dev".into(),
                    timeout_s: Some(10),
                    machine: Some("mini".into()),
                    name: Some("remote-web".into()),
                    ready: Some("READY-ON-MINI".into()),
                }))
                .await,
        );
        assert!(!error, "{restarted}");
        assert_eq!(restarted["ready"], true, "{restarted}");
        assert_eq!(restarted["state"], "working", "{restarted}");
        assert_ne!(restarted["task_id"].as_str().unwrap(), task_id);

        // 6. Older peer lacking remote_named_commands_v1 returns feature_unsupported without creating a mirror task.
        let legacy_router = axum::Router::new()
            .route(
                "/api/capabilities",
                axum::routing::get(|| async {
                    axum::Json(json!({
                        "capabilities": ["agent_mcp"],
                        "transport_versions": [1, 2],
                    }))
                }),
            )
            .route(
                "/api/tasks",
                axum::routing::get(|| async { axum::Json(json!({ "tasks": [] })) }),
            );
        let legacy_peer = Peer {
            peer_id: "peer-legacy".into(),
            server_id: "srv-legacy".into(),
            name: "legacy".into(),
            url: serve(legacy_router).await,
            token: "legacy-tok".into(),
            device_id: "dev-osk".into(),
            transport_key: None,
            transport_min_version: 1,
            added_ms: 0,
            last_seen_ms: Some(crate::tasks::domain::now_ms()),
            capabilities: vec![],
            manifest: None,
            unauthorized: false,
        };
        osk_state.peers.store_for_test(legacy_peer).await;
        let tasks_before = osk_state
            .tasks
            .list_for(None, None, 50)
            .await
            .unwrap()
            .len();
        let (error, _, unsupported) = answer(
            later
                .exec_run(Parameters(ExecRunArgs {
                    cwd: "~".into(),
                    command: "npm run dev".into(),
                    timeout_s: Some(10),
                    machine: Some("legacy".into()),
                    name: Some("legacy-web".into()),
                    ready: Some("READY".into()),
                }))
                .await,
        );
        assert!(error, "{unsupported}");
        assert_eq!(unsupported["error"], "feature_unsupported", "{unsupported}");
        assert!(
            unsupported["message"]
                .as_str()
                .unwrap_or_default()
                .contains("upgrade"),
            "{unsupported}"
        );
        let tasks_after = osk_state
            .tasks
            .list_for(None, None, 50)
            .await
            .unwrap()
            .len();
        assert_eq!(
            tasks_before, tasks_after,
            "feature_unsupported must fail before recording a mirror task"
        );
    }
}
