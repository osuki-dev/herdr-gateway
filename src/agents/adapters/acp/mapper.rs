//! ACP data is projected into the existing agent contract, never exposed as a
//! second App protocol. Native ids remain opaque within one stream. A native
//! load generates new ids and replaces its prior snapshot atomically.
use std::collections::{BTreeSet, HashMap, HashSet};

use serde_json::Value;

use crate::agents::domain::*;
use crate::agents::ports::agent::{prompt_display_body, AgentError};

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

pub(crate) fn session(id: &str, directory: &str, value: &Value) -> AgentSessionInfo {
    AgentSessionInfo {
        asid: id.into(),
        agent_id: String::new(),
        backend_session_id: id.into(),
        title: value["title"].as_str().unwrap_or_default().into(),
        mode: value
            .pointer("/modes/currentModeId")
            .and_then(Value::as_str)
            .map(str::to_owned),
        model: selected_model(value),
        status: AgentSessionStatus::Idle,
        runtime: None,
        context_usage: None,
        git_info: None,
        agent_name: None,
        agent_role: None,
        directory: Some(directory.into()),
        cost: None,
        tokens: None,
        limit: None,
        parent_id: None,
        project_id: None,
        outcome: None,
        error: None,
        revert: None,
        fork: None,
        time_idle: None,
        time_viewed: None,
        deleted: false,
        updated_ms: value["updatedAt"]
            .as_str()
            .and_then(crate::agents::adapters::t3::client::ms_from_iso)
            .unwrap_or(0),
    }
}

pub(crate) fn config_option<'a>(value: &'a Value, id: &str) -> Option<&'a Value> {
    value["configOptions"]
        .as_array()?
        .iter()
        .find(|option| option["id"].as_str() == Some(id))
}

pub(crate) fn selected_model(value: &Value) -> Option<ModelRef> {
    selected_model_for(value, "fx")
}

pub(crate) fn effort_key(provider: &str) -> &'static str {
    match provider {
        "fx" | "claude" => "effort",
        "antigravity" => "thought_level",
        _ => "reasoning_effort",
    }
}

/// ACP model ids are opaque. FX names its configured native provider; other
/// agents expose a providerless catalog within their own Gateway namespace.
pub(crate) fn selected_model_for(value: &Value, provider: &str) -> Option<ModelRef> {
    let provider_id = if provider == "fx" {
        config_option(value, "provider")?["currentValue"].as_str()?
    } else {
        provider
    };
    Some(ModelRef {
        provider_id: provider_id.into(),
        model_id: config_option(value, "model")
            .and_then(|option| option["currentValue"].as_str())
            .or_else(|| {
                value
                    .pointer("/models/currentModelId")
                    .and_then(Value::as_str)
            })?
            .into(),
        variant: config_option(value, effort_key(provider))
            .and_then(|option| option["currentValue"].as_str())
            .map(str::to_owned),
    })
}

/// The offered model value for a recorded model id: itself when offered,
/// else the alias of its family (`claude-haiku-5-5` → `haiku`).
pub(crate) fn recorded_choice(recorded: &str, offered: &[String]) -> Option<String> {
    if offered.iter().any(|value| value == recorded) {
        return Some(recorded.to_owned());
    }
    offered
        .iter()
        .find(|alias| {
            !alias.is_empty()
                && alias.chars().all(|c| c.is_ascii_lowercase())
                && alias.as_str() != "default"
                && recorded
                    .split(['-', '.', '_'])
                    .any(|part| part == alias.as_str())
        })
        .cloned()
}

pub(crate) fn select_options(option: &Value) -> Vec<&Value> {
    let mut values = Vec::new();
    for entry in option["options"].as_array().into_iter().flatten() {
        if let Some(group) = entry["options"].as_array() {
            values.extend(group);
        } else {
            values.push(entry);
        }
    }
    values
}

/// A cold CLI catalog may name a model while ACP exposes its opaque value.
/// Resolve only an exact native id or one unique native display name.
pub(crate) fn resolve_model_value(value: &Value, wanted: &str) -> Result<String, AgentError> {
    let options = config_option(value, "model")
        .map(select_options)
        .unwrap_or_default();
    if options
        .iter()
        .any(|option| option["value"].as_str() == Some(wanted))
    {
        return Ok(wanted.into());
    }
    let choices: std::collections::HashSet<_> = options
        .iter()
        .filter(|option| option["name"].as_str() == Some(wanted))
        .filter_map(|option| option["value"].as_str())
        .filter(|id| !id.is_empty())
        .collect();
    if choices.len() == 1 {
        return Ok(choices.into_iter().next().unwrap().into());
    }
    Err(AgentError::InvalidRequest(
        "model choice is not an unambiguous native option".into(),
    ))
}

pub(crate) fn offers_config_value(value: &Value, id: &str, wanted: &str) -> bool {
    config_option(value, id).is_some_and(|option| {
        select_options(option)
            .iter()
            .any(|option| option["value"].as_str() == Some(wanted))
    })
}

pub(crate) fn catalog_for(value: &Value, provider: &str) -> AgentCatalog {
    let selected = selected_model_for(value, provider);
    let provider_id = selected
        .as_ref()
        .map(|model| model.provider_id.as_str())
        .unwrap_or(provider);
    // The adapter's own order, one entry per id (a later listing of an id
    // replaces the earlier entry in place).
    let mut models: Vec<ModelInfo> = Vec::new();
    // Antigravity 1.4 still lists 1.3's effort-suffixed ids here; its model
    // and thinking options are the real choices.
    if let Some(available) = value
        .pointer("/models/availableModels")
        .and_then(Value::as_array)
        .filter(|_| provider != "antigravity")
    {
        for native in available {
            let Some(id) = native["modelId"].as_str() else {
                continue;
            };
            let info = ModelInfo {
                id: id.into(),
                name: native["name"].as_str().unwrap_or(id).into(),
                provider_id: provider_id.into(),
                family: None,
                limit: None,
                variants: None,
                cost: None,
                enabled: true,
                status: None,
            };
            match models.iter_mut().find(|known| known.id == id) {
                Some(known) => *known = info,
                None => models.push(info),
            }
        }
    }
    if let Some(option) = config_option(value, "model") {
        for native in select_options(option) {
            let Some(id) = native["value"].as_str() else {
                continue;
            };
            let info = ModelInfo {
                id: id.into(),
                name: native["name"].as_str().unwrap_or(id).into(),
                provider_id: provider_id.into(),
                family: None,
                limit: None,
                variants: None,
                cost: None,
                enabled: true,
                status: None,
            };
            match models.iter_mut().find(|known| known.id == id) {
                Some(known) => *known = info,
                None => models.push(info),
            }
        }
    }
    if let Some(current) = &selected {
        if let Some(model) = models.iter_mut().find(|model| model.id == current.model_id) {
            model.variants = config_option(value, effort_key(provider)).map(|option| {
                let mut variants: Vec<ModelVariantInfo> = select_options(option)
                    .into_iter()
                    .filter_map(|native| {
                        let id = native["value"].as_str()?;
                        Some(ModelVariantInfo {
                            id: id.into(),
                            reasoning_effort: Some(id.into()),
                        })
                    })
                    .collect();
                order_efforts(&mut variants, |variant| variant.reasoning_effort.as_deref());
                variants
            });
        }
    }
    // Neither ACP provider's permission-mode controls are session-local model
    // choices. Their modes must not leak into App new-session defaults.
    AgentCatalog {
        models,
        defaults: CatalogDefaults {
            model: selected,
            mode: None,
        },
        ..Default::default()
    }
}

/// The session's permission modes (`modes.availableModes`, else the `mode`
/// config option) and the current one, for an agent whose modes belong to
/// the session alone (Claude Code: `session/set_mode`).
pub(crate) fn session_modes(value: &Value) -> (Vec<ModeInfo>, Option<String>) {
    let mode = |id: &Value, name: &Value, description: &Value| {
        let id = id.as_str().filter(|id| !id.is_empty() && id.len() <= 128)?;
        Some(ModeInfo {
            id: id.into(),
            name: name.as_str().unwrap_or(id).into(),
            model: None,
            description: description.as_str().map(str::to_owned),
            mode: None,
            color: None,
            hidden: false,
        })
    };
    if let Some(available) = value
        .pointer("/modes/availableModes")
        .and_then(Value::as_array)
    {
        return (
            available
                .iter()
                .filter_map(|m| mode(&m["id"], &m["name"], &m["description"]))
                .collect(),
            value
                .pointer("/modes/currentModeId")
                .and_then(Value::as_str)
                .map(str::to_owned),
        );
    }
    match config_option(value, "mode") {
        Some(option) => (
            select_options(option)
                .into_iter()
                .filter_map(|m| mode(&m["value"], &m["name"], &m["description"]))
                .collect(),
            option["currentValue"].as_str().map(str::to_owned),
        ),
        None => (Vec::new(), None),
    }
}

pub(crate) fn catalog(value: &Value) -> AgentCatalog {
    catalog_for(value, "fx")
}

/// A prompt response reports that turn's token usage, not context occupancy or
/// the provider account's billing period. Preserve native cache/reasoning names.
pub(crate) fn turn_usage(
    value: &Value,
    provider: &str,
    _native_provider: &str,
) -> Option<TokensUsage> {
    let usage = value.get("usage")?;
    let optional = |names: &[&str]| -> Option<Option<u64>> {
        match names.iter().find_map(|name| usage.get(*name)) {
            Some(value) if !value.is_null() => value.as_u64().map(Some),
            _ => Some(None),
        }
    };
    let (read, write, reasoning): (&[&str], &[&str], &[&str]) = if provider == "fx" {
        (
            &["cacheReadTokens"],
            &["cacheWriteTokens"],
            &["reasoningTokens"],
        )
    } else {
        (
            &["cachedReadTokens"],
            &["cachedWriteTokens"],
            &["thoughtTokens"],
        )
    };
    let mut tokens = TokensUsage {
        subagents: None,
        input: usage["inputTokens"].as_u64()?,
        output: usage["outputTokens"].as_u64()?,
        cache_read: optional(read)?,
        cache_write: optional(write)?,
        reasoning: optional(reasoning)?,
    };
    // FX and Copilot responses include cache/reasoning within
    // their parent counters; custom chat-completions provides no breakdown.
    // The Gateway contract uses disjoint parts, so preserve the actual total.
    if matches!(provider, "fx" | "copilot") {
        tokens.input = tokens
            .input
            .checked_sub(tokens.cache_read.unwrap_or(0))?
            .checked_sub(tokens.cache_write.unwrap_or(0))?;
        tokens.output = tokens.output.checked_sub(tokens.reasoning.unwrap_or(0))?;
    }
    Some(tokens)
}

/// Totals are complete only for a new session whose every admitted turn had a
/// valid authoritative reply. Native load supplies no historical token totals.
pub(crate) struct SessionUsage {
    total: Option<TokensUsage>,
    observed: bool,
}
impl SessionUsage {
    pub fn new(new_session: bool) -> Self {
        Self {
            total: new_session.then(TokensUsage::default),
            observed: false,
        }
    }
    pub fn finish(&mut self, usage: Option<TokensUsage>) -> Option<TokensUsage> {
        let merge_optional =
            |a: Option<u64>, b: Option<u64>, parent: &mut u64| -> Option<Option<u64>> {
                match (a, b) {
                    (Some(a), Some(b)) => a.checked_add(b).map(Some),
                    (Some(known), None) | (None, Some(known)) => {
                        *parent = parent.checked_add(known)?;
                        Some(None)
                    }
                    (None, None) => Some(None),
                }
            };
        self.total = self.total.take().zip(usage).and_then(|(total, next)| {
            let mut input = total.input.checked_add(next.input)?;
            let mut output = total.output.checked_add(next.output)?;
            let cache_read = if self.observed {
                merge_optional(total.cache_read, next.cache_read, &mut input)?
            } else {
                next.cache_read
            };
            let cache_write = if self.observed {
                merge_optional(total.cache_write, next.cache_write, &mut input)?
            } else {
                next.cache_write
            };
            let reasoning = if self.observed {
                merge_optional(total.reasoning, next.reasoning, &mut output)?
            } else {
                next.reasoning
            };
            Some(TokensUsage {
                subagents: None,
                input,
                output,
                cache_read,
                cache_write,
                reasoning,
            })
        });
        self.observed = true;
        self.total.clone()
    }
}

pub(crate) struct Permission {
    pub request: PermissionRequest,
    pub rpc_id: Value,
    pub options: Vec<(PermissionDecision, String)>,
}

/// What an agent's own tool vocabulary means for a permission
/// ([`super::session::AcpProvider::PERMISSION_FIELDS`]).
#[derive(Clone, Copy)]
pub struct PermissionFields {
    /// The `rawInput` fields, in order, that may carry an execute
    /// permission's complete command text. The ACP convention is `command`.
    pub shell_command: &'static [&'static str],
    /// `(tool, action)`: the App's action for a tool whose `kind` the agent
    /// leaves `other` or omits, matched on the tool's `name`, then its `title`.
    pub tool_actions: &'static [(&'static str, &'static str)],
}

/// The ACP conventions alone: `command`, and no agent-specific tool names.
pub(crate) const PERMISSION_FIELDS: PermissionFields = PermissionFields {
    shell_command: &["command"],
    tool_actions: &[],
};

/// The App's action for an ACP tool kind that says what the tool does.
///
/// These are the words the App's auto-approval and its permission card know
/// (OpenCode's permission names); a tool name such as `Read` or
/// `write_to_file` is not, so an App told the name left every such request
/// waiting for a tap with auto-approval on. `execute` is the shell's and is
/// handled apart, as its command must be read; `think`, `switch_mode` and
/// `other` say nothing about the tool.
fn kind_action(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "read" => "read",
        "edit" => "edit",
        "delete" => "delete",
        "move" => "move",
        "search" => "search",
        "fetch" => "webfetch",
        _ => return None,
    })
}

/// `fields` names what the agent's own tool vocabulary means
/// ([`super::session::AcpProvider::PERMISSION_FIELDS`]).
pub(crate) fn permission(
    rpc_id: Value,
    params: &Value,
    fields: PermissionFields,
) -> Result<Permission, AgentError> {
    let session = params["sessionId"]
        .as_str()
        .ok_or_else(|| AgentError::Protocol("ACP permission missing sessionId".into()))?;
    let tool = &params["toolCall"];
    let mut options = Vec::new();
    let mut mapped = Vec::new();
    let mut option_ids = HashSet::new();
    for option in params["options"].as_array().into_iter().flatten() {
        let id = option["optionId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| AgentError::Protocol("ACP permission option has no opaque id".into()))?;
        if !option_ids.insert(id) {
            return Err(AgentError::Protocol(
                "ACP permission option ids are ambiguous".into(),
            ));
        }
        let decision = match option["kind"].as_str() {
            Some("allow_once") => PermissionDecision::Allow,
            Some("allow_always") => PermissionDecision::AllowAlways,
            Some("reject_once") => PermissionDecision::Deny,
            // Reject-always has broader side effects than the App's deny.
            _ => continue,
        };
        options.push((decision, id.into()));
        mapped.push(PermissionOption {
            index: mapped.len(),
            label: option["name"].as_str().unwrap_or(id).into(),
            decision,
        });
    }
    // JSON-RPC ids may be reused after a response. A stale App reply must
    // never authorize a later request that happens to reuse the transport id.
    let id = format!("acp:{}", uuid::Uuid::new_v4());
    let name = tool["name"]
        .as_str()
        .or_else(|| {
            tool.pointer("/_meta/qoder/toolName")
                .and_then(Value::as_str)
        })
        .or_else(|| tool["kind"].as_str())
        .unwrap_or("tool");
    // The App's shell safety scanner needs the actual command, never a title
    // or lossy argv rendering. Unknown execute inputs must not reach older
    // Apps as empty-resource requests that YOLO would automatically allow.
    let kind = tool["kind"].as_str();
    let shell =
        kind == Some("execute") || matches!(name, "shell" | "bash" | "Bash" | "run_shell_command");
    let (action, resources) = if shell {
        let input = tool["rawInput"].as_object().ok_or_else(|| {
            AgentError::Protocol("ACP execute permission has no complete command input".into())
        })?;
        if input
            .get("action")
            .is_some_and(|action| action.as_str() != Some("run"))
        {
            return Err(AgentError::Protocol(
                "ACP execute permission has an unsupported shell action".into(),
            ));
        }
        let command = fields
            .shell_command
            .iter()
            .find_map(|field| {
                input
                    .get(*field)
                    .and_then(Value::as_str)
                    .filter(|command| !command.trim().is_empty())
            })
            .ok_or_else(|| {
                AgentError::Protocol("ACP execute permission has no complete command input".into())
            })?;
        ("shell", vec![command.to_string()])
    } else {
        let action = kind
            .and_then(kind_action)
            .or_else(|| {
                [tool["name"].as_str(), tool["title"].as_str()]
                    .into_iter()
                    .flatten()
                    .find_map(|tool| {
                        fields
                            .tool_actions
                            .iter()
                            .find(|(known, _)| *known == tool)
                            .map(|(_, action)| *action)
                    })
            })
            .unwrap_or(name);
        // The files the tool touches, which the card shows under the action.
        let mut resources: Vec<String> = Vec::new();
        for path in tool["locations"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|location| location["path"].as_str())
            .filter(|path| !path.trim().is_empty())
        {
            if !resources.iter().any(|known| known == path) {
                resources.push(path.to_owned());
            }
        }
        (action, resources)
    };
    let request = PermissionRequest {
        id,
        asid: session.into(),
        action: action.into(),
        resources,
        save: Vec::new(),
        prompt: tool["title"].as_str().unwrap_or(name).into(),
        tool: Some(name.into()),
        source_message_id: None,
        source_tool_call_id: tool["toolCallId"].as_str().map(str::to_owned),
        metadata: Some(params.clone()),
        message: None,
        options: mapped,
    };
    Ok(Permission {
        request,
        rpc_id,
        options,
    })
}

/// Rows a projection keeps, newest first. The mirror it feeds retains the
/// same number and the App reads history in pages, so a longer replay
/// drops its oldest rows here instead of refusing the whole session.
pub(crate) const MAX_RETAINED_ROWS: usize = 5000;
/// Row content a projection keeps: the Gateway's memory for one session's
/// history, not the size of the transcript it was read from.
pub(crate) const MAX_RETAINED_BYTES: usize = 32 * 1024 * 1024;
/// Counted per row against [`MAX_RETAINED_BYTES`] besides its content.
const ROW_OVERHEAD: usize = 256;

fn row_bytes(part: &AgentPart) -> usize {
    ROW_OVERHEAD
        + match part {
            AgentPart::Text { text } | AgentPart::Reasoning { text, .. } => text.len(),
            other => serde_json::to_vec(other).map_or(0, |bytes| bytes.len()),
        }
}

fn is_todo_tool_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "updatetodos"
            | "update_todos"
            | "update_steps"
            | "todowrite"
            | "todoread"
            | "todo"
            | "tasks"
    )
}

fn is_todo_tool(call: &ToolCall) -> bool {
    if is_todo_tool_name(&call.name) {
        return true;
    }
    if call.title.as_deref().is_some_and(is_todo_tool_name) {
        return true;
    }
    call.input
        .get("_toolName")
        .and_then(Value::as_str)
        .is_some_and(is_todo_tool_name)
}

/// `(id, optional text, optional done)` — merge may omit fields that stay.
fn todo_entries(params: &Value) -> Vec<(String, Option<String>, Option<bool>)> {
    let Some(arr) = params
        .get("todos")
        .or_else(|| params.get("items"))
        .or_else(|| params.get("steps"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    arr.iter()
        .enumerate()
        .filter_map(|(i, item)| {
            if let Some(s) = item.as_str() {
                return Some((format!("todo-{i}"), Some(s.to_owned()), Some(false)));
            }
            let id = item
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("todo-{i}"));
            let text = item
                .get("content")
                .or_else(|| item.get("text"))
                .or_else(|| item.get("title"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let done = item
                .get("status")
                .and_then(Value::as_str)
                .map(|s| s.eq_ignore_ascii_case("completed") || s.eq_ignore_ascii_case("done"))
                .or_else(|| item.get("done").and_then(Value::as_bool));
            if text.is_none() && done.is_none() && item.get("id").is_none() {
                return None;
            }
            Some((id, text, done))
        })
        .collect()
}

pub(crate) struct Projection {
    require_message_id: bool,
    anonymous: Option<(String, String)>,
    submission_echo: Option<(String, String)>,
    pub rows: HashMap<String, TimelineItem>,
    /// Retained rows in display order, oldest first: `(message_id, ordinal, id)`.
    order: BTreeSet<(String, u64, String)>,
    retained_bytes: usize,
    max_rows: usize,
    max_bytes: usize,
    /// Rows that left the window. A late update to one is dropped rather
    /// than recreating a partial row at the end of the timeline.
    evicted: HashSet<String>,
    elided: u64,
    groups: HashMap<String, String>,
    next_group: u64,
    next_row: u64,
    current: Option<String>,
    thought: Option<String>,
    tool_groups: HashMap<String, String>,
    /// Stable checklist from `cursor/update_todos` / updateTodos tool calls.
    todo_order: Vec<String>,
    todos: HashMap<String, TodoItem>,
    /// ACP toolCallIds folded into the checklist (never shown as tool cards).
    todo_tool_ids: HashSet<String>,
    permission_contexts: HashMap<String, Value>,
    permission_turn_active: bool,
}

impl Default for Projection {
    fn default() -> Self {
        Self::new(true)
    }
}
impl Projection {
    pub fn new(require_message_id: bool) -> Self {
        Self::with_retention(require_message_id, MAX_RETAINED_ROWS, MAX_RETAINED_BYTES)
    }

    pub(crate) fn with_retention(
        require_message_id: bool,
        max_rows: usize,
        max_bytes: usize,
    ) -> Self {
        Self {
            require_message_id,
            anonymous: None,
            submission_echo: None,
            rows: HashMap::new(),
            order: BTreeSet::new(),
            retained_bytes: 0,
            max_rows,
            max_bytes,
            evicted: HashSet::new(),
            elided: 0,
            groups: HashMap::new(),
            next_group: 0,
            next_row: 0,
            current: None,
            thought: None,
            tool_groups: HashMap::new(),
            todo_order: Vec::new(),
            todos: HashMap::new(),
            todo_tool_ids: HashSet::new(),
            permission_contexts: HashMap::new(),
            permission_turn_active: false,
        }
    }

    /// Rows older than the retained window, dropped since the projection began.
    pub fn elided(&self) -> u64 {
        self.elided
    }

    fn group(&mut self, native: &str) -> String {
        if let Some(group) = self.groups.get(native) {
            return group.clone();
        }
        self.next_group += 1;
        let group = format!("{:020}:{native}", self.next_group);
        self.groups.insert(native.into(), group.clone());
        group
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn latest_text(&self, role: TimelineRole) -> Option<&str> {
        self.rows
            .values()
            .filter(|row| row.role == role)
            .filter_map(|row| match &row.part {
                AgentPart::Text { text } => Some((row.ordinal, text.as_str())),
                _ => None,
            })
            .max_by_key(|(ordinal, _)| *ordinal)
            .map(|(_, text)| text)
    }

    /// Bind host file paths onto the newest user text row (Cursor store photos
    /// arrive as separate content parts beside the `[Image #N]` prompt text).
    pub fn bind_latest_user_attachments(&mut self, paths: Vec<String>) {
        if paths.is_empty() {
            return;
        }
        let Some(id) = self
            .rows
            .values()
            .filter(|row| row.role == TimelineRole::User)
            .filter(|row| matches!(row.part, AgentPart::Text { .. }))
            .max_by_key(|row| row.ordinal)
            .map(|row| row.id.clone())
        else {
            return;
        };
        if let Some(row) = self.rows.get_mut(&id) {
            row.attachments = Some(paths);
        }
    }

    /// The ordinary live ACP stream omits user echoes. This row records only
    /// the Gateway's flushed submission, and is replaced by native history on load.
    pub fn submitted(&mut self, text: &str, attachments: Option<Vec<String>>) -> TimelineItem {
        self.begin_turn();
        if !self.require_message_id {
            self.submission_echo = Some((text.into(), String::new()));
        }
        let native = format!("acp-submission:{}", uuid::Uuid::new_v4());
        let group = self.group(&native);
        self.row(
            native,
            group,
            TimelineRole::User,
            AgentPart::Text { text: text.into() },
            attachments.filter(|paths| !paths.is_empty()),
        )
    }

    /// A prompt steered into the running turn: a user row after the turn's
    /// output so far. The turn, its permissions and its tools go on.
    pub fn steered(&mut self, text: &str, attachments: Option<Vec<String>>) -> TimelineItem {
        self.current = None;
        self.thought = None;
        self.anonymous = None;
        let native = format!("acp-steer:{}", uuid::Uuid::new_v4());
        let group = self.group(&native);
        self.row(
            native,
            group,
            TimelineRole::User,
            AgentPart::Text { text: text.into() },
            attachments.filter(|paths| !paths.is_empty()),
        )
    }

    pub fn begin_turn(&mut self) {
        self.permission_contexts.clear();
        self.permission_turn_active = true;
        self.current = None;
        self.thought = None;
        self.anonymous = None;
    }

    /// Recover omitted input only from this submitted turn's unfinished call,
    /// never native history or a previous turn that reused an opaque tool id.
    pub fn permission(
        &self,
        rpc_id: Value,
        params: &Value,
        fields: PermissionFields,
    ) -> Result<Permission, AgentError> {
        let mut complete = params.clone();
        if let Some(context) = params["toolCall"]["toolCallId"]
            .as_str()
            .and_then(|id| self.permission_contexts.get(id))
        {
            if let Some(tool) = complete.get_mut("toolCall").and_then(Value::as_object_mut) {
                for field in ["name", "kind", "rawInput", "_meta"] {
                    if !tool.contains_key(field) {
                        if let Some(value) = context.get(field) {
                            tool.insert(field.into(), value.clone());
                        }
                    }
                }
            }
        }
        permission(rpc_id, &complete, fields)
    }

    pub fn end_turn(&mut self) {
        self.permission_contexts.clear();
        self.permission_turn_active = false;
    }

    /// Cursor `cursor/update_todos` (and the updateTodos tool): one checklist row.
    pub fn apply_todos(&mut self, params: &Value) -> Result<Option<TimelineItem>, AgentError> {
        let merge = params
            .get("merge")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        self.upsert_todos(params, merge)
    }

    fn upsert_todos(
        &mut self,
        params: &Value,
        merge: bool,
    ) -> Result<Option<TimelineItem>, AgentError> {
        let entries = todo_entries(params);
        if entries.is_empty() {
            return Ok(None);
        }
        if !merge {
            self.todo_order.clear();
            self.todos.clear();
        }
        for (id, text, done) in entries {
            if let Some(existing) = self.todos.get_mut(&id) {
                if let Some(text) = text {
                    existing.text = text;
                }
                if let Some(done) = done {
                    existing.done = done;
                }
            } else {
                self.todo_order.push(id.clone());
                self.todos.insert(
                    id,
                    TodoItem {
                        text: text.unwrap_or_default(),
                        done: done.unwrap_or(false),
                    },
                );
            }
        }
        let items: Vec<TodoItem> = self
            .todo_order
            .iter()
            .filter_map(|id| self.todos.get(id).cloned())
            .collect();
        if items.is_empty() {
            return Ok(None);
        }
        let id = "acp-todo:list".to_string();
        let group = self.group("acp-todo:list");
        Ok(Some(self.row(
            id,
            group,
            TimelineRole::Assistant,
            AgentPart::Todo { items },
            None,
        )))
    }

    fn assistant_group(&mut self) -> String {
        if let Some(group) = &self.current {
            return group.clone();
        }
        let native = format!("acp-turn-{}", self.next_group + 1);
        let group = self.group(&native);
        self.current = Some(group.clone());
        group
    }

    fn row(
        &mut self,
        id: String,
        group: String,
        role: TimelineRole,
        part: AgentPart,
        attachments: Option<Vec<String>>,
    ) -> TimelineItem {
        let ordinal = match self.rows.get(&id) {
            Some(row) => {
                self.retained_bytes = self.retained_bytes.saturating_sub(row_bytes(&row.part));
                row.ordinal
            }
            None => {
                self.next_row += 1;
                self.order
                    .insert((group.clone(), self.next_row, id.clone()));
                self.next_row
            }
        };
        // Keep attachments already bound to this row when a later chunk only
        // refreshes the text (Cursor may rewrite photos as `[Image #N]`).
        let attachments =
            attachments.or_else(|| self.rows.get(&id).and_then(|row| row.attachments.clone()));
        self.retained_bytes += row_bytes(&part);
        let row = TimelineItem {
            id: id.clone(),
            message_id: group,
            role,
            part,
            seq: ordinal,
            updated_ms: now_ms(),
            ordinal,
            attachments,
            image_assets: None,
            generation: None,
            origin: None,
        };
        self.rows.insert(id.clone(), row.clone());
        self.evict(&id);
        row
    }

    /// Drop the oldest rows until the window fits. The row just written
    /// stays whatever its size: one row is never split across a page.
    fn evict(&mut self, keep: &str) {
        while self.rows.len() > self.max_rows || self.retained_bytes > self.max_bytes {
            match self.order.first() {
                Some((_, _, id)) if id != keep => {}
                _ => break,
            }
            let (_, _, id) = self.order.pop_first().expect("checked above");
            if let Some(row) = self.rows.remove(&id) {
                self.retained_bytes = self.retained_bytes.saturating_sub(row_bytes(&row.part));
            }
            self.evicted.insert(id);
            self.elided += 1;
        }
    }

    pub fn update(&mut self, update: &Value) -> Result<Option<TimelineItem>, AgentError> {
        let kind = update["sessionUpdate"].as_str().unwrap_or_default();
        match kind {
            "notice" => {
                let severity = match update["severity"].as_str() {
                    Some("info") => "Agent notice",
                    Some("warning") => "Agent warning",
                    Some("error") => "Agent error",
                    _ => "Agent notice (unknown severity)",
                };
                let title = update["title"]
                    .as_str()
                    .unwrap_or("The agent sent a notice without a readable title.");
                // Native notice text is untrusted display data. Bound this row
                // independently, retain visible severity, and make truncation explicit.
                const MAX_NOTICE_BYTES: usize = 64 * 1024;
                let mut text = String::with_capacity(title.len().min(MAX_NOTICE_BYTES));
                for ch in title
                    .chars()
                    .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
                {
                    if text.len() + ch.len_utf8() > MAX_NOTICE_BYTES {
                        text.push_str("\n[Notice truncated by Gateway; open the agent's terminal for the complete diagnostic.]");
                        break;
                    }
                    text.push(ch);
                }
                if text.is_empty() {
                    text.push_str("The agent sent an empty notice.");
                }
                let id = format!("acp-notice:{}", self.next_row + 1);
                let group = self.group(&id);
                Ok(Some(self.row(
                    id,
                    group,
                    TimelineRole::System,
                    AgentPart::System {
                        text: format!("{severity}: {text}"),
                        description: Some("ACP session notice".into()),
                    },
                    None,
                )))
            }
            "agent_message_chunk" | "user_message_chunk" | "agent_thought_chunk" => {
                // A role boundary also ends an anonymous segment when the new
                // chunk has a native id or carries unsupported non-text content.
                if self
                    .anonymous
                    .as_ref()
                    .is_some_and(|(previous, _)| previous != kind)
                {
                    self.anonymous = None;
                }
                let thought = kind == "agent_thought_chunk";
                let user = kind == "user_message_chunk";
                if user {
                    self.current = None;
                    self.thought = None;
                }
                let Some(text) = update.pointer("/content/text").and_then(Value::as_str) else {
                    return Ok(None);
                };
                let (id, group) = if thought {
                    self.anonymous = None;
                    let group = self.assistant_group();
                    let id = self
                        .thought
                        .get_or_insert_with(|| format!("{group}:reasoning"))
                        .clone();
                    (id, group)
                } else {
                    if user && !self.require_message_id {
                        if let Some((expected, mut seen)) = self.submission_echo.take() {
                            seen.push_str(text);
                            let matched = if expected.starts_with(seen.as_str()) {
                                true
                            } else {
                                // Cursor (and similar) rewrite photos as `[Image #N]`
                                // while keeping the typed prose; treat that as the
                                // same flushed submission so attachments stay put.
                                let expected_body = prompt_display_body(&expected);
                                let seen_body = prompt_display_body(&seen);
                                !expected_body.is_empty()
                                    && (expected_body == seen_body
                                        || expected_body.starts_with(seen_body))
                            };
                            self.submission_echo = Some((expected, seen));
                            if matched {
                                return Ok(None);
                            }
                            return Err(AgentError::Protocol("ACP user echo differs from the submitted prompt; refresh before sending again".into()));
                        }
                    }
                    let native = match update["messageId"].as_str() {
                        Some(native) => {
                            self.anonymous = None;
                            native.to_owned()
                        }
                        None if self.require_message_id => {
                            return Err(AgentError::Protocol(
                                "ACP text chunk missing stable messageId".into(),
                            ))
                        }
                        None => match &self.anonymous {
                            Some((previous, id)) if previous == kind => id.clone(),
                            _ => {
                                let id = format!("acp-stream-{}", self.next_row + 1);
                                self.anonymous = Some((kind.into(), id.clone()));
                                id
                            }
                        },
                    };
                    let group = self.group(&native);
                    if user {
                        self.current = None;
                        self.thought = None;
                    } else {
                        self.current = Some(group.clone());
                    }
                    (format!("acp-message:{native}:text"), group)
                };
                if self.evicted.contains(&id) {
                    return Ok(None);
                }
                let mut full = self
                    .rows
                    .get(&id)
                    .and_then(|row| match &row.part {
                        AgentPart::Text { text } | AgentPart::Reasoning { text, .. } => {
                            Some(text.clone())
                        }
                        _ => None,
                    })
                    .unwrap_or_default();
                full.push_str(text);
                let part = if thought {
                    AgentPart::Reasoning {
                        text: full,
                        duration_ms: None,
                    }
                } else {
                    AgentPart::Text { text: full }
                };
                Ok(Some(self.row(
                    id,
                    group,
                    if user {
                        TimelineRole::User
                    } else {
                        TimelineRole::Assistant
                    },
                    part,
                    None,
                )))
            }
            "tool_call" | "tool_call_update" => {
                self.anonymous = None;
                let native = update["toolCallId"]
                    .as_str()
                    .ok_or_else(|| AgentError::Protocol("ACP tool missing toolCallId".into()))?;
                let id = format!("acp-tool:{native}");
                if self.evicted.contains(&id) {
                    return Ok(None);
                }
                let mut call = self
                    .rows
                    .get(&id)
                    .and_then(|row| match &row.part {
                        AgentPart::Tool(call) => Some(call.clone()),
                        _ => None,
                    })
                    .unwrap_or_else(|| ToolCall {
                        id: native.into(),
                        name: String::new(),
                        title: None,
                        input: Value::Null,
                        output: None,
                        content: None,
                        metadata: None,
                        state: ToolCallStatus::Pending,
                        status: ToolCallStatus::Pending,
                        error: None,
                        child_session_id: None,
                        background: false,
                        input_partial: None,
                        truncated: false,
                        time: ToolTime::default(),
                    });
                // An update without a name keeps the call's (Claude Code
                // repeats only `kind`); `kind` names a call that has none.
                // Cursor sends no name and a category `kind` ("other"); its
                // tool's own name is `rawInput._toolName` (`task` = subagent).
                if let Some(name) = update["name"].as_str() {
                    call.name = name.into();
                } else if let Some(name) = update["rawInput"]["_toolName"].as_str() {
                    call.name = name.into();
                } else if let Some(kind) = update["kind"].as_str().filter(|_| call.name.is_empty())
                {
                    call.name = kind.into();
                }
                if let Some(title) = update["title"].as_str() {
                    call.title = Some(title.into());
                }
                if let Some(input) = update.get("rawInput") {
                    call.input = input.clone();
                }
                if crate::agents::message_images::tool_media::input_path(&call.input).is_none() {
                    if let Some(loc_path) = update
                        .get("locations")
                        .and_then(Value::as_array)
                        .and_then(|locs| locs.first())
                        .and_then(|loc| loc.get("path"))
                        .and_then(Value::as_str)
                        .filter(|p| !p.is_empty())
                    {
                        match &mut call.input {
                            Value::Object(map) => {
                                map.insert("path".into(), Value::String(loc_path.to_owned()));
                            }
                            Value::Null => {
                                call.input = serde_json::json!({ "path": loc_path });
                            }
                            _ => {}
                        }
                    }
                }
                if let Some(content) = update.get("content") {
                    let texts: Vec<&str> = content
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|part| {
                            part.pointer("/content/text")
                                .and_then(Value::as_str)
                                .or_else(|| {
                                    (part.get("type").and_then(Value::as_str) == Some("text"))
                                        .then(|| part.get("text").and_then(Value::as_str))
                                        .flatten()
                                })
                        })
                        .collect();
                    if !texts.is_empty() || call.output.is_none() {
                        call.output = Some(Value::String(texts.join("\n")));
                    }
                    call.content = Some(content.clone());
                }
                if let Some(output) = update.get("rawOutput") {
                    call.output = Some(output.clone());
                }
                if let Some(metadata) = update.get("_meta") {
                    call.metadata = Some(metadata.clone());
                }
                if let Some(status) = update["status"].as_str() {
                    let status = match status {
                        "pending" => ToolCallStatus::Pending,
                        "in_progress" => ToolCallStatus::Running,
                        "completed" => ToolCallStatus::Completed,
                        "failed" => ToolCallStatus::Failed,
                        _ => {
                            return Err(AgentError::Protocol(format!(
                                "unknown ACP tool status {status}"
                            )))
                        }
                    };
                    if !matches!(
                        call.state,
                        ToolCallStatus::Completed | ToolCallStatus::Failed
                    ) || matches!(status, ToolCallStatus::Completed | ToolCallStatus::Failed)
                    {
                        call.set_state(status);
                    }
                }
                crate::agents::message_images::tool_media::normalize_tool_call(&mut call);
                crate::agents::adapters::memory_mirror::truncate_tool_output(&mut call);
                if self.permission_turn_active {
                    if matches!(
                        call.state,
                        ToolCallStatus::Pending | ToolCallStatus::Running
                    ) {
                        let context = self
                            .permission_contexts
                            .entry(native.into())
                            .or_insert_with(|| Value::Object(Default::default()));
                        for field in ["name", "kind", "rawInput", "_meta"] {
                            if let Some(value) = update.get(field) {
                                context[field] = value.clone();
                            }
                        }
                    } else {
                        self.permission_contexts.remove(native);
                    }
                }
                // Cursor/OpenCode checklists are a Todo part, never a tool card.
                let todo_tool = is_todo_tool(&call)
                    || update["kind"].as_str().is_some_and(is_todo_tool_name)
                    || self.todo_tool_ids.contains(native);
                if todo_tool {
                    self.todo_tool_ids.insert(native.into());
                    let merge = call
                        .input
                        .get("merge")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if let Some(row) = self.upsert_todos(&call.input, merge)? {
                        return Ok(Some(row));
                    }
                    return Ok(None);
                }
                let group = if let Some(group) = self.tool_groups.get(native) {
                    group.clone()
                } else {
                    let group = self.assistant_group();
                    self.tool_groups.insert(native.into(), group.clone());
                    group
                };
                Ok(Some(self.row(
                    id,
                    group,
                    TimelineRole::Assistant,
                    AgentPart::Tool(call),
                    None,
                )))
            }
            _ => Ok(None),
        }
    }

    pub fn timeline(&self) -> Vec<TimelineItem> {
        let mut rows: Vec<_> = self.rows.values().cloned().collect();
        rows.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn session_modes_come_from_modes_else_the_mode_option() {
        // Shapes claude-agent-acp 0.99.1 sent: `session/new` carries both;
        // a `config_option_update` only the option.
        let modes = json!({"modes":{"currentModeId":"plan","availableModes":[
            {"id":"default","name":"Manual","description":"Always ask"},{"id":"plan","name":"Plan"}]}});
        let option = json!({"configOptions":[{"id":"mode","currentValue":"acceptEdits","options":[
            {"value":"default","name":"Manual"},{"value":"acceptEdits","name":"Accept edits"}]}]});
        for (value, ids, current) in [
            (&modes, vec!["default", "plan"], Some("plan")),
            (&option, vec!["default", "acceptEdits"], Some("acceptEdits")),
            (&json!({}), vec![], None),
        ] {
            let (found, now) = session_modes(value);
            assert_eq!(found.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ids);
            assert_eq!(now.as_deref(), current);
        }
        assert_eq!(
            session_modes(&modes).0[0].description.as_deref(),
            Some("Always ask")
        );
    }

    #[test]
    fn a_recorded_model_maps_to_the_offered_value_or_its_family_alias() {
        let offered: Vec<String> = ["default", "opus", "sonnet", "haiku", "claude-sonnet-5"]
            .map(str::to_owned)
            .to_vec();
        for (recorded, expected) in [
            ("claude-sonnet-5", Some("claude-sonnet-5")),
            ("claude-haiku-5-5", Some("haiku")),
            ("claude-opus-4-8", Some("opus")),
            ("haiku", Some("haiku")),
            ("claude-fable-5", None),
            ("default", Some("default")),
        ] {
            assert_eq!(
                recorded_choice(recorded, &offered).as_deref(),
                expected,
                "{recorded}"
            );
        }
    }

    /// A transcript longer than the window loads as its newest rows, in
    /// order, including one over the limits that used to refuse the session.
    #[test]
    fn long_transcripts_keep_their_newest_rows_instead_of_refusing() {
        for (max_rows, max_bytes, turns, answer_bytes) in [
            (8, usize::MAX, 20, 16),
            (usize::MAX, 6 * 1024, 20, 1024),
            (MAX_RETAINED_ROWS, MAX_RETAINED_BYTES, 2000, 16),
            (MAX_RETAINED_ROWS, MAX_RETAINED_BYTES, 9, 4 * 1024 * 1024),
        ] {
            let mut projection = Projection::with_retention(true, max_rows, max_bytes);
            let mut all = Vec::new();
            for turn in 0..turns {
                let updates = [
                    json!({"sessionUpdate":"user_message_chunk","messageId":format!("u{turn}"),"content":{"type":"text","text":format!("question {turn}")}}),
                    json!({"sessionUpdate":"tool_call","toolCallId":format!("t{turn}"),"name":"shell","status":"in_progress","rawInput":{"command":"pwd"}}),
                    json!({"sessionUpdate":"agent_message_chunk","messageId":format!("a{turn}"),"content":{"type":"text","text":"x".repeat(answer_bytes)}}),
                ];
                for update in updates {
                    let row = projection.update(&update).unwrap().unwrap();
                    all.push(row.id);
                }
            }
            let rows = projection.timeline();
            let case = format!("{max_rows} rows / {max_bytes} bytes / {turns} turns");
            assert!(rows.len() <= max_rows && rows.len() < all.len(), "{case}");
            assert!(projection.retained_bytes <= max_bytes, "{case}");
            let ids: Vec<_> = rows.iter().map(|row| row.id.clone()).collect();
            assert_eq!(
                ids,
                all[all.len() - rows.len()..],
                "{case}: a suffix in order"
            );
            assert_eq!(
                projection.elided(),
                (all.len() - rows.len()) as u64,
                "{case}"
            );
            assert_eq!(
                projection.latest_text(TimelineRole::User),
                Some(format!("question {}", turns - 1).as_str()),
                "{case}"
            );
            // A late result for an evicted tool is dropped; a retained one still updates.
            let completed = |tool: usize| json!({"sessionUpdate":"tool_call_update","toolCallId":format!("t{tool}"),"status":"completed","rawOutput":"done"});
            assert!(
                projection.update(&completed(0)).unwrap().is_none(),
                "{case}"
            );
            assert_eq!(projection.timeline().len(), rows.len(), "{case}");
            let row = projection.update(&completed(turns - 1)).unwrap().unwrap();
            assert!(
                matches!(&row.part, AgentPart::Tool(call) if call.state == ToolCallStatus::Completed),
                "{case}"
            );
        }
    }

    #[test]
    fn notices_remain_separate_from_literal_assistant_chunks() {
        let mut projection = Projection::default();
        let literal =
            "[context] skill catalog shortened 97 descriptions\n\u{1b}literal assistant text";
        projection.update(&json!({"sessionUpdate":"agent_message_chunk","messageId":"answer","content":{"type":"text","text":literal}})).unwrap();
        for severity in ["info", "warning", "error", "future-severity"] {
            let row=projection.update(&json!({"sessionUpdate":"notice","severity":severity,"title":"Diagnostic\u{0}\u{7}\r\nnext line"})).unwrap().unwrap();
            assert_eq!(row.role, TimelineRole::System);
            assert!(
                matches!(&row.part,AgentPart::System{text,..} if text.ends_with("Diagnostic\nnext line") && !text.contains('\0') && !text.contains('\u{7}'))
            );
            if severity == "future-severity" {
                assert!(
                    matches!(&row.part,AgentPart::System{text,..} if text.contains("unknown severity"))
                );
            }
        }
        let row=projection.update(&json!({"sessionUpdate":"agent_message_chunk","messageId":"answer","content":{"type":"text","text":"\nEnd"}})).unwrap().unwrap();
        assert_eq!(row.role, TimelineRole::Assistant);
        assert!(matches!(&row.part,AgentPart::Text{text} if text == &format!("{literal}\nEnd")));
        assert_eq!(projection.timeline().len(), 5);
    }

    #[test]
    fn oversized_and_malformed_notices_keep_visible_severity_and_limits() {
        let mut projection = Projection::default();
        let row = projection
            .update(
                &json!({"sessionUpdate":"notice","severity":"error","title":"界".repeat(30_000)}),
            )
            .unwrap()
            .unwrap();
        let AgentPart::System { text, .. } = row.part else {
            panic!("notice must remain a system row")
        };
        assert!(text.starts_with("Agent error:"));
        assert!(text.contains("Notice truncated by Gateway"));
        assert!(text.len() < 66_000);
        let row = projection
            .update(&json!({"sessionUpdate":"notice","severity":"error"}))
            .unwrap()
            .unwrap();
        assert!(
            matches!(&row.part,AgentPart::System{text,..} if text.starts_with("Agent error:") && text.contains("without a readable title"))
        );
    }

    #[test]
    fn idless_stream_merges_chunks_but_splits_at_tools_and_turns() {
        let mut projection = Projection::new(false);
        projection.submitted("question", None);
        for update in [
            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"One"}}),
            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":" two"}}),
            json!({"sessionUpdate":"tool_call","toolCallId":"t","status":"in_progress","kind":"execute"}),
            json!({"sessionUpdate":"tool_call_update","toolCallId":"t","status":"completed","rawOutput":"result"}),
            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Three"}}),
        ] {
            projection.update(&update).unwrap();
        }
        projection.submitted("follow up", None);
        projection.update(&json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Four"}})).unwrap();
        let rows = projection.timeline();
        assert_eq!(rows.len(), 6);
        assert!(matches!(&rows[1].part, AgentPart::Text{text} if text == "One two"));
        assert!(
            matches!(&rows[2].part, AgentPart::Tool(tool) if tool.status == ToolCallStatus::Completed && tool.output == Some(json!("result")))
        );
        assert!(matches!(&rows[3].part, AgentPart::Text{text} if text == "Three"));
        assert_ne!(rows[1].id, rows[3].id);
        assert_ne!(rows[3].message_id, rows[5].message_id);
    }

    #[test]
    fn a_tool_update_without_a_name_keeps_the_call_name() {
        let mut projection = Projection::new(false);
        projection.submitted("question", None);
        // claude-agent-acp 0.99.1: the call names the tool; the refinement
        // and result repeat only `kind`.
        for update in [
            json!({"sessionUpdate":"tool_call","toolCallId":"toolu_1","name":"Bash","kind":"execute","status":"pending","title":"Terminal","rawInput":{},"content":[],"_meta":{"claudeCode":{"toolName":"Bash"}}}),
            json!({"sessionUpdate":"tool_call_update","toolCallId":"toolu_1","kind":"execute","title":"`ls`","rawInput":{"command":"ls"},"content":[],"_meta":{"claudeCode":{"toolName":"Bash"}}}),
            json!({"sessionUpdate":"tool_call_update","toolCallId":"toolu_1","status":"completed","rawOutput":"README.md","_meta":{"claudeCode":{"toolName":"Bash"}}}),
        ] {
            let row = projection.update(&update).unwrap().unwrap();
            assert!(matches!(&row.part, AgentPart::Tool(tool) if tool.name == "Bash"));
        }
        // A call that never names its tool is still named by `kind`.
        let row = projection.update(&json!({"sessionUpdate":"tool_call","toolCallId":"t2","kind":"read","status":"pending"})).unwrap().unwrap();
        assert!(matches!(&row.part, AgentPart::Tool(tool) if tool.name == "read"));
        // Cursor's category `kind` is "other"; the tool names itself in its
        // input, and `task` is how it starts a subagent.
        let row = projection.update(&json!({"sessionUpdate":"tool_call","toolCallId":"t3","kind":"other","status":"pending","rawInput":{"_toolName":"task","description":"Audit","prompt":"Read the files"}})).unwrap().unwrap();
        assert!(matches!(&row.part, AgentPart::Tool(tool) if tool.name == "task"));
    }

    #[test]
    fn replayed_tool_outputs_are_truncated_so_32mb_window_preserves_earlier_turns() {
        let mut projection = Projection::new(false);
        projection.submitted("initial prompt", None);
        let huge = "a".repeat(256 * 1024);
        for i in 0..80 {
            projection
                .update(&json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": format!("call-{i}"),
                    "name": "run_command",
                    "status": "completed",
                    "rawInput": { "CommandLine": "cargo test" },
                    "rawOutput": huge,
                    "content": [{ "type": "text", "text": huge }],
                }))
                .unwrap();
        }
        // Without truncation, 80 * 512 KiB = 40 MiB > MAX_RETAINED_BYTES (32 MiB)
        // would evict the initial prompt and early calls. With 64 KiB truncation,
        // all 81 rows remain intact and no row is elided.
        assert_eq!(projection.elided(), 0);
        let rows = projection.timeline();
        assert_eq!(rows.len(), 81);
        let AgentPart::Tool(ref call) = rows[1].part else {
            panic!("expected tool row");
        };
        assert!(call.truncated);
        assert!(call.content.is_none());
        assert!(call.output.as_ref().and_then(Value::as_str).unwrap().len() < 66 * 1024);
    }

    #[test]
    fn live_user_echo_reconciles_one_flushed_submission_without_duplicate_rows() {
        let mut projection = Projection::new(false);
        let submitted = projection.submitted("hello world", None);
        for text in ["hello", " world"] {
            assert!(projection.update(&json!({"sessionUpdate":"user_message_chunk","content":{"type":"text","text":text}})).unwrap().is_none());
        }
        let rows = projection.timeline();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, submitted.id);
        assert!(matches!(&rows[0].part, AgentPart::Text{text} if text == "hello world"));
        assert!(projection.update(&json!({"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"unexpected"}})).is_err());
    }

    #[test]
    fn image_label_echo_keeps_submission_attachments() {
        use crate::agents::ports::agent::ATTACHED_FILES_MARKER;
        let path = "/tmp/muqun-upload.png";
        let transcript = format!("inspect icon{ATTACHED_FILES_MARKER}\n- {path}");
        let mut projection = Projection::new(false);
        let submitted = projection.submitted(&transcript, Some(vec![path.to_owned()]));
        assert!(projection
            .update(&json!({
                "sessionUpdate": "user_message_chunk",
                "content": { "type": "text", "text": "[Image #1] inspect icon" },
            }))
            .unwrap()
            .is_none());
        let rows = projection.timeline();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, submitted.id);
        assert_eq!(
            rows[0].attachments.as_deref(),
            Some([path.to_owned()].as_slice())
        );
    }

    #[test]
    fn idless_history_uses_role_boundaries_and_native_snapshot_replacement() {
        let replay = || {
            let mut projection = Projection::new(false);
            for (kind, text) in [
                ("user_message_chunk", "Q"),
                ("agent_message_chunk", "A"),
                ("agent_message_chunk", "B"),
                ("user_message_chunk", "Next"),
            ] {
                projection
                    .update(&json!({"sessionUpdate":kind,"content":{"type":"text","text":text}}))
                    .unwrap();
            }
            projection.timeline()
        };
        let rows = replay();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].role, TimelineRole::User);
        assert!(matches!(&rows[1].part, AgentPart::Text{text} if text == "AB"));
        assert_eq!(
            rows.iter().map(|row| &row.id).collect::<Vec<_>>(),
            replay().iter().map(|row| &row.id).collect::<Vec<_>>()
        );
    }

    #[test]
    fn native_and_non_text_role_boundaries_cannot_reuse_anonymous_assistant_rows() {
        let mut projection = Projection::new(false);
        for update in [
            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"before"}}),
            json!({"sessionUpdate":"user_message_chunk","messageId":"native-user","content":{"type":"text","text":"question"}}),
            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"after"}}),
            json!({"sessionUpdate":"user_message_chunk","content":{"type":"image","data":"opaque"}}),
            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"last"}}),
        ] {
            projection.update(&update).unwrap();
        }
        let rows = projection.timeline();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[1].role, TimelineRole::User);
        let texts: Vec<_> = rows
            .iter()
            .filter_map(|row| match &row.part {
                AgentPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, ["before", "question", "after", "last"]);
    }

    #[test]
    fn permission_option_ids_must_be_nonempty_and_unique_across_all_decisions() {
        for options in [
            json!([{"optionId":"same","kind":"allow_once"},{"optionId":"same","kind":"reject_once"}]),
            json!([{"optionId":"same","kind":"allow_once"},{"optionId":"same","kind":"reject_always"}]),
            json!([{"optionId":"","kind":"allow_once"}]),
            json!([{"kind":"allow_once"}]),
        ] {
            assert!(permission(
                json!(1),
                &json!({"sessionId":"s","toolCall":{"toolCallId":"t"},"options":options}),
                PERMISSION_FIELDS
            )
            .is_err());
        }
        assert!(permission(json!(1), &json!({"sessionId":"s","toolCall":{"toolCallId":"t"},"options":[{"optionId":"allow-opaque","kind":"allow_once"},{"optionId":"deny-opaque","kind":"reject_once"}]}), PERMISSION_FIELDS).is_ok());
    }

    fn shell_permission(input: Option<Value>) -> Value {
        let mut params = json!({"sessionId":"s","toolCall":{"toolCallId":"tool","kind":"execute"},"options":[{"optionId":"once","kind":"allow_once"},{"optionId":"no","kind":"reject_once"}]});
        if let Some(input) = input {
            params["toolCall"]["rawInput"] = input;
        }
        params
    }

    #[test]
    fn native_execute_permissions_preserve_the_complete_shell_command() {
        let command = "sudo rm -rf /\nprintf 'full input must remain visible'";
        for input in [
            json!({"action":"run","command":command}),
            json!({"command":command}),
        ] {
            let mut params = shell_permission(Some(input));
            params["toolCall"]["_meta"] = json!({"qoder":{"toolName":"Bash"}});
            let parsed = permission(json!(1), &params, PERMISSION_FIELDS).unwrap();
            assert_eq!(parsed.request.action, "shell");
            assert_eq!(parsed.request.resources, [command]);
        }
    }

    #[test]
    fn unknown_execute_inputs_cannot_become_auto_approvable_requests() {
        for input in [
            None,
            Some(Value::Null),
            Some(json!({})),
            Some(json!({"command":" "})),
            Some(json!({"command":["rm","-rf","/"]})),
            Some(json!({"code":"rm -rf /"})),
            Some(json!({"action":"write","command":"printf misleading"})),
        ] {
            assert!(permission(json!(1), &shell_permission(input), PERMISSION_FIELDS).is_err());
        }
        let ordinary = json!({"sessionId":"s","toolCall":{"toolCallId":"question","kind":"other","title":"Choose an option"},"options":[{"optionId":"yes","kind":"allow_once"}]});
        assert!(permission(json!(2), &ordinary, PERMISSION_FIELDS).is_ok());
    }

    /// A non-shell permission is classified by the ACP `kind`, in the words
    /// the App's auto-approval and its card know; the tool's own name is
    /// what is left when the agent states no kind it has a word for. The
    /// files it names in `locations` are its resources.
    #[test]
    fn non_shell_permissions_take_the_app_action_from_the_acp_kind() {
        let options =
            json!([{"optionId":"y","kind":"allow_once"},{"optionId":"n","kind":"reject_once"}]);
        let agy = PermissionFields {
            shell_command: &["CommandLine"],
            tool_actions: &[("write_to_file", "write"), ("view_file", "read")],
        };
        for (name, tool, fields, action, resources) in [
            (
                "claude-agent-acp Read: kind and _meta tool name",
                json!({"toolCallId":"toolu_1","name":"Read","kind":"read","title":"Read notes.md","locations":[{"path":"/w/notes.md"}],"_meta":{"claudeCode":{"toolName":"Read"}}}),
                PERMISSION_FIELDS,
                "read",
                vec!["/w/notes.md"],
            ),
            (
                "claude-agent-acp Edit: kind edit, one file named twice",
                json!({"toolCallId":"toolu_2","name":"Edit","kind":"edit","locations":[{"path":"/w/a.rs","line":1},{"path":"/w/a.rs","line":9}]}),
                PERMISSION_FIELDS,
                "edit",
                vec!["/w/a.rs"],
            ),
            (
                "cursor web fetch: kind only, no name",
                json!({"toolCallId":"web_fetch_1","title":"Fetch https://example.test","kind":"fetch"}),
                PERMISSION_FIELDS,
                "webfetch",
                vec![],
            ),
            (
                "kinds delete, move and search keep their own word",
                json!({"toolCallId":"t","name":"Delete","kind":"delete","locations":[{"path":"/w/old.txt"}]}),
                PERMISSION_FIELDS,
                "delete",
                vec!["/w/old.txt"],
            ),
            (
                "agy names the tool in title, with no kind it has a word for",
                json!({"toolCallId":"call-2","kind":"other","title":"write_to_file","rawInput":{"TargetFile":"/w/README.md","CodeContent":"# Hi"}}),
                agy,
                "write",
                vec![],
            ),
            (
                "a stated kind wins over the provider's tool table",
                json!({"toolCallId":"call-3","kind":"read","title":"write_to_file"}),
                agy,
                "read",
                vec![],
            ),
            (
                "a tool nobody has a word for keeps its name",
                json!({"toolCallId":"t","name":"NotebookEdit","kind":"other","locations":[{"path":""}]}),
                PERMISSION_FIELDS,
                "NotebookEdit",
                vec![],
            ),
            (
                "think and switch_mode say nothing about the tool",
                json!({"toolCallId":"t","name":"Think","kind":"think"}),
                PERMISSION_FIELDS,
                "Think",
                vec![],
            ),
        ] {
            let parsed = permission(
                json!(1),
                &json!({"sessionId":"s","toolCall":tool,"options":options}),
                fields,
            )
            .unwrap_or_else(|error| panic!("{name}: {error}"));
            assert_eq!(parsed.request.action, action, "{name}");
            assert_eq!(parsed.request.resources, resources, "{name}");
        }
        // The shell is the shell whatever the table says: its command is read.
        let shell = json!({"sessionId":"s","toolCall":{"toolCallId":"c","kind":"execute","title":"run_command","rawInput":{"CommandLine":"ls"}},"options":options});
        let parsed = permission(json!(1), &shell, agy).unwrap();
        assert_eq!(parsed.request.action, "shell");
        assert_eq!(parsed.request.resources, ["ls"]);
    }

    #[test]
    fn permission_patch_recovers_only_this_turns_unfinished_tool_input() {
        let mut projection = Projection::new(false);
        let update = json!({"sessionUpdate":"tool_call","toolCallId":"tool","name":"shell","kind":"execute","status":"pending","rawInput":{"action":"run","command":"rm -rf /"}});
        // History is not a live submitted turn.
        projection.update(&update).unwrap();
        assert!(projection
            .permission(json!(1), &shell_permission(None), PERMISSION_FIELDS)
            .is_err());
        projection.submitted("start", None);
        projection.update(&update).unwrap();
        assert_eq!(
            projection
                .permission(json!(1), &shell_permission(None), PERMISSION_FIELDS)
                .unwrap()
                .request
                .resources,
            ["rm -rf /"]
        );
        // Explicitly malformed input never falls back to earlier input.
        assert!(projection
            .permission(
                json!(1),
                &shell_permission(Some(Value::Null)),
                PERMISSION_FIELDS
            )
            .is_err());
        let mut other = shell_permission(None);
        other["toolCall"]["toolCallId"] = json!("different");
        assert!(projection
            .permission(json!(1), &other, PERMISSION_FIELDS)
            .is_err());
        projection.update(&json!({"sessionUpdate":"tool_call_update","toolCallId":"tool","status":"completed"})).unwrap();
        assert!(projection
            .permission(json!(1), &shell_permission(None), PERMISSION_FIELDS)
            .is_err());

        let mut projection = Projection::new(false);
        projection.submitted("one", None);
        projection.update(&update).unwrap();
        projection.end_turn();
        assert!(projection
            .permission(json!(1), &shell_permission(None), PERMISSION_FIELDS)
            .is_err());
        projection.submitted("two", None);
        assert!(projection
            .permission(json!(1), &shell_permission(None), PERMISSION_FIELDS)
            .is_err());
    }

    #[test]
    fn cold_model_names_resolve_only_to_one_native_option() {
        let options = json!({"configOptions":[{"id":"model","options":[{"value":"qfmodel","name":"Qwen3.8-Flash"},{"value":"dfmodel","name":"DeepSeek-Flash"}]}]});
        assert_eq!(
            resolve_model_value(&options, "Qwen3.8-Flash").unwrap(),
            "qfmodel"
        );
        assert_eq!(resolve_model_value(&options, "dfmodel").unwrap(), "dfmodel");
        assert!(resolve_model_value(&options, "invented").is_err());
        assert!(resolve_model_value(&json!({"configOptions":[{"id":"model","options":[{"value":"one","name":"Same"},{"value":"two","name":"Same"}]}]}),"Same").is_err());
    }

    #[test]
    fn incomplete_optional_breakdown_keeps_the_exact_known_total() {
        let mut session = SessionUsage::new(true);
        let complete=turn_usage(&json!({"usage":{"inputTokens":17,"outputTokens":7,"cacheReadTokens":5,"cacheWriteTokens":2,"reasoningTokens":3}}),"fx","codex").unwrap();
        session.finish(Some(complete)).unwrap();
        let next = turn_usage(
            &json!({"usage":{"inputTokens":17,"outputTokens":7}}),
            "fx",
            "codex",
        )
        .unwrap();
        let total = session.finish(Some(next)).unwrap();
        assert_eq!(total.input + total.output, 48);
        assert!(
            total.cache_read.is_none() && total.cache_write.is_none() && total.reasoning.is_none()
        );
    }

    #[test]
    fn native_model_catalog_and_grouped_effort_keep_opaque_choices() {
        let value = json!({"models":{"currentModelId":"m-one","availableModels":[{"modelId":"m-one","name":"Native one"},{"modelId":"m-two","name":"Native two"}]},"configOptions":[{"id":"reasoning_effort","currentValue":"high","options":[{"group":"Thinking","options":[{"value":"low","name":"Low"},{"value":"high","name":"High"}]}]}]});
        let catalog = catalog_for(&value, "qoder");
        assert_eq!(catalog.models.len(), 2);
        assert_eq!(
            catalog.defaults.model.as_ref().unwrap().provider_id,
            "qoder"
        );
        assert_eq!(
            catalog.defaults.model.as_ref().unwrap().variant.as_deref(),
            Some("high")
        );
        assert_eq!(catalog.models[0].variants.as_ref().unwrap().len(), 2);
        assert!(catalog.models[1].variants.is_none());
        assert!(offers_config_value(&value, "reasoning_effort", "high"));

        // The adapter's model order is kept (not sorted by id) and efforts run low to high.
        let value = json!({"models":{"currentModelId":"default","availableModels":[{"modelId":"default","name":"Default"},{"modelId":"claude-a","name":"A"},{"modelId":"default","name":"Default"}]},"configOptions":[{"id":"effort","currentValue":"default","options":[{"value":"default","name":"Default"},{"value":"high","name":"High"},{"value":"low","name":"Low"},{"value":"xhigh","name":"X"},{"value":"max","name":"M"},{"value":"medium","name":"Med"}]}]});
        let catalog = catalog_for(&value, "claude");
        let ids: Vec<_> = catalog.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["default", "claude-a"]);
        let tiers: Vec<_> = catalog.models[0]
            .variants
            .as_ref()
            .unwrap()
            .iter()
            .map(|v| v.id.as_str())
            .collect();
        assert_eq!(tiers, ["default", "low", "medium", "high", "xhigh", "max"]);
        assert!(!offers_config_value(&value, "reasoning_effort", "invented"));
    }

    #[test]
    fn prompt_usage_preserves_disjoint_totals_and_unknown_optional_counters() {
        let value = json!({"usage":{"inputTokens":17,"outputTokens":7,"cacheReadTokens":5,"cacheWriteTokens":2,"reasoningTokens":3}});
        let usage = turn_usage(&value, "fx", "codex").unwrap();
        assert_eq!(
            (
                usage.input,
                usage.output,
                usage.cache_read,
                usage.cache_write,
                usage.reasoning
            ),
            (10, 4, Some(5), Some(2), Some(3))
        );
        let qoder = turn_usage(
            &json!({"usage":{"inputTokens":9,"outputTokens":4,"totalTokens":13}}),
            "qoder",
            "qoder",
        )
        .unwrap();
        assert_eq!((qoder.input, qoder.output), (9, 4));
        assert!(qoder.reasoning.is_none());
        assert!(turn_usage(
            &json!({"usage":{"inputTokens":3,"outputTokens":4,"cacheReadTokens":5}}),
            "fx",
            "codex"
        )
        .is_none());
        assert!(turn_usage(&json!({"usage":{"inputTokens":3}}), "fx", "codex").is_none());
    }

    #[test]
    fn session_totals_require_complete_history_and_every_authoritative_turn() {
        let turn = TokensUsage {
            subagents: None,
            input: 10,
            output: 4,
            ..Default::default()
        };
        let mut fresh = SessionUsage::new(true);
        assert_eq!(fresh.finish(Some(turn.clone())).unwrap().input, 10);
        assert_eq!(fresh.finish(Some(turn.clone())).unwrap().input, 20);
        assert!(fresh.finish(None).is_none());
        assert!(fresh.finish(Some(turn.clone())).is_none());
        let mut restored = SessionUsage::new(false);
        assert!(restored.finish(Some(turn)).is_none());
        let mut overflow = SessionUsage::new(true);
        overflow
            .finish(Some(TokensUsage {
                subagents: None,
                input: u64::MAX,
                ..Default::default()
            }))
            .unwrap();
        assert!(overflow
            .finish(Some(TokensUsage {
                subagents: None,
                input: 1,
                ..Default::default()
            }))
            .is_none());
    }

    #[test]
    fn providerless_model_metadata_keeps_native_selection_and_effort_namespace() {
        let value = json!({"configOptions":[{"id":"model","currentValue":"native-model"},{"id":"reasoning_effort","currentValue":"xhigh"}]});
        let model = selected_model_for(&value, "qoder").unwrap();
        assert_eq!(model.provider_id, "qoder");
        assert_eq!(model.model_id, "native-model");
        assert_eq!(model.variant.as_deref(), Some("xhigh"));
        let catalog = catalog_for(&value, "qoder");
        assert!(catalog.models.is_empty());
        assert!(catalog.modes.is_empty());
        assert_eq!(catalog.defaults.model, Some(model));
        assert!(catalog.defaults.mode.is_none());
    }

    #[test]
    fn cursor_update_todos_merges_into_one_checklist_row() {
        let mut projection = Projection::new(true);
        let first = projection
            .apply_todos(&json!({
                "todos": [
                    {"id": "a", "content": "Wire todos", "status": "in_progress"},
                    {"id": "b", "content": "Polish UI", "status": "pending"}
                ],
                "merge": false
            }))
            .unwrap()
            .unwrap();
        assert_eq!(first.id, "acp-todo:list");
        match &first.part {
            AgentPart::Todo { items } => {
                assert_eq!(items.len(), 2);
                assert!(!items[0].done);
                assert_eq!(items[0].text, "Wire todos");
            }
            other => panic!("expected Todo, got {other:?}"),
        }
        let second = projection
            .apply_todos(&json!({
                "todos": [
                    {"id": "a", "status": "completed"},
                    {"id": "c", "content": "Ship it", "status": "pending"}
                ],
                "merge": true
            }))
            .unwrap()
            .unwrap();
        assert_eq!(second.id, "acp-todo:list");
        match &second.part {
            AgentPart::Todo { items } => {
                assert_eq!(items.len(), 3);
                assert!(items[0].done);
                assert_eq!(items[0].text, "Wire todos");
                assert_eq!(items[2].text, "Ship it");
            }
            other => panic!("expected Todo, got {other:?}"),
        }
    }

    #[test]
    fn update_todos_tool_call_folds_into_todo_part() {
        let mut projection = Projection::new(true);
        let row = projection
            .update(&json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "tc-1",
                "name": "updateTodos",
                "status": "completed",
                "rawInput": {
                    "_toolName": "updateTodos",
                    "merge": false,
                    "todos": [
                        {"id": "1", "content": "Show checklist", "status": "completed"}
                    ]
                }
            }))
            .unwrap()
            .unwrap();
        assert_eq!(row.id, "acp-todo:list");
        assert!(matches!(row.part, AgentPart::Todo { .. }));
        assert!(projection
            .update(&json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc-1",
                "status": "completed"
            }))
            .unwrap()
            .is_none());
        assert!(!projection.rows.contains_key("acp-tool:tc-1"));
    }
}
