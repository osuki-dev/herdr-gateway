use super::form::FormRequest;
use super::permission::PermissionRequest;
use super::session::{AgentErrorInfo, ModelRef, TokensUsage};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimelineRole {
    User,
    Assistant,
    System,
}

/// The state of one tool call. OpenCode's own set is
/// `streaming | running | completed | error`; `pending` covers the window
/// between `session.tool.input.started` (which carries the name) and
/// `session.tool.called` (which carries the input).
///
/// `failed` is the wire name for the error state, kept from the previous
/// release so existing clients keep working; `error` is accepted on the way in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallStatus {
    Pending,
    Streaming,
    Running,
    Completed,
    #[serde(rename = "failed", alias = "error")]
    Failed,
}

/// `Session.Message.Assistant.Tool.time`. `ran` is dispatch and `completed` is
/// finish, so the duration is `completed - ran`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ToolTime {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ran: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed: Option<u64>,
}

impl ToolTime {
    pub fn is_empty(&self) -> bool {
        self.created.is_none() && self.ran.is_none() && self.completed.is_none()
    }
}

/// One tool call, assembled either from a message refetch or incrementally from
/// `session.tool.*` events joined on the call id.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// A short label for the card header. OpenCode has no `title` field, so
    /// this is derived from the tool name and its input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub input: serde_json::Value,
    /// Text content joined into one string, kept for clients written against
    /// the previous release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<serde_json::Value>,
    /// `Tool.Content[]` verbatim: `{type:"text", text}` and
    /// `{type:"file", uri, mime, name?}` items.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<serde_json::Value>,
    /// The tool's own metadata, verbatim and therefore in OpenCode's camelCase:
    /// `files` (a `FileDiff.Info[]`) for `edit`, `sessionID`/`status` for
    /// `subagent`, `exit`/`status` for `shell`, `truncated` for all of them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
    /// The tool state. `status` is the same value under the name the previous
    /// release used.
    pub state: ToolCallStatus,
    pub status: ToolCallStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<AgentErrorInfo>,
    /// The child session a `subagent`/`task` call is driving, lifted out of
    /// `metadata.sessionID` so the app can deep-link while it is still running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_session_id: Option<String>,
    /// The tool was detached by `POST .../background` or reports itself as
    /// backgrounded.
    #[serde(default, skip_serializing_if = "is_false")]
    pub background: bool,
    /// The tool's input as it arrives, before it is valid JSON to parse.
    ///
    /// OpenCode streams a tool call's arguments as
    /// `session.tool.input.delta`, and until this the gateway threw those
    /// away: a pending card showed the tool's name and nothing else, however
    /// long the arguments took. This is the concatenation so far, so a card
    /// can show the command being typed. It exists only while `state` is
    /// `streaming`, and is dropped the moment a real `input` lands.
    ///
    /// Capped at [`MAX_TOOL_INPUT_PARTIAL_BYTES`]; a longer input simply stops
    /// growing here, and the whole of it arrives as `input` a moment later.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_partial: Option<String>,
    /// `metadata.truncated`: the result the user is reading is clipped.
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "ToolTime::is_empty")]
    pub time: ToolTime,
}

/// How much of a streaming tool input is kept.
///
/// It is a preview on a card that is about to be replaced by the parsed
/// input, not a document: 8 KiB is more than a reader can take in and small
/// enough that a runaway argument cannot grow the mirror.
pub const MAX_TOOL_INPUT_PARTIAL_BYTES: usize = 8 * 1024;

/// Append a streamed chunk to a partial input, stopping at the cap and never
/// splitting a character.
pub fn push_input_partial(buffer: &mut String, delta: &str) {
    if buffer.len() >= MAX_TOOL_INPUT_PARTIAL_BYTES {
        return;
    }
    let room = MAX_TOOL_INPUT_PARTIAL_BYTES - buffer.len();
    if delta.len() <= room {
        buffer.push_str(delta);
        return;
    }
    let mut cut = room;
    while cut > 0 && !delta.is_char_boundary(cut) {
        cut -= 1;
    }
    buffer.push_str(&delta[..cut]);
}

fn is_false(v: &bool) -> bool {
    !*v
}

impl ToolCall {
    pub fn set_state(&mut self, state: ToolCallStatus) {
        self.state = state;
        self.status = state;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionStatus {
    Started,
    Running,
    Completed,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    pub text: String,
    pub done: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentPart {
    Text {
        text: String,
    },
    Reasoning {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
    },
    Tool(ToolCall),
    Diff {
        file: String,
        diff: String,
    },
    Todo {
        items: Vec<TodoItem>,
    },
    Approval {
        request: PermissionRequest,
    },
    Form {
        request: FormRequest,
    },
    Status {
        text: String,
    },
    /// A compaction boundary: `Session.Message.Compaction`. `summary` is the
    /// compacted history, `recent` the retained tail.
    Compaction {
        status: CompactionStatus,
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        recent: Option<String>,
        /// First retained upstream message, scoped to this session. The message
        /// may be outside the loaded page; never interpret the ID as text.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        keep_message_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        tokens: Option<TokensUsage>,
        #[serde(skip_serializing_if = "Option::is_none")]
        cost: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<AgentErrorInfo>,
    },
    /// `Session.Message.Skill`: a skill the agent activated.
    Skill {
        skill: String,
        name: String,
        text: String,
    },
    /// `Session.Message.Shell`: a shell run outside the tool loop, including
    /// one detached into the background.
    Shell {
        shell_id: String,
        command: String,
        status: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        exit: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        output: Option<String>,
        #[serde(default, skip_serializing_if = "is_false")]
        truncated: bool,
    },
    /// `Session.Message.ModelSelected`.
    ModelSwitched {
        model: ModelRef,
        #[serde(skip_serializing_if = "Option::is_none")]
        previous: Option<ModelRef>,
    },
    /// `Session.Message.AgentSelected`.
    AgentSwitched {
        mode: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        previous: Option<String>,
    },
    /// `Session.Message.Synthetic`: text injected into the history that the
    /// user did not type.
    Synthetic {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        description: Option<String>,
    },
    /// `Session.Message.System`.
    System {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        description: Option<String>,
    },
    /// `Session.Message.LocationSwitched`: the session moved directory.
    LocationSwitched {
        directory: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        previous: Option<String>,
    },
}

/// How a part sorts against its siblings when two share an ordinal, which the
/// live stream does: reasoning and text both start at ordinal 0.
fn kind_rank(part: &AgentPart) -> u8 {
    match part {
        AgentPart::Reasoning { .. } => 0,
        AgentPart::Text { .. } => 1,
        AgentPart::Tool(_) => 2,
        _ => 3,
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TimelineItem {
    pub id: String,
    pub message_id: String,
    pub role: TimelineRole,
    pub part: AgentPart,
    pub seq: u64,
    pub updated_ms: u64,
    /// Position within the message. Exact once the message has been read back
    /// from OpenCode; while streaming it is the event's own ordinal.
    #[serde(default)]
    pub ordinal: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Vec<String>>,
    /// The images a text part's markdown embeds by host path, each resolved to
    /// the gateway asset that serves it. Never stored: attached on the way out
    /// (see `agents::message_images`), so the text itself stays as the agent
    /// wrote it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_assets: Option<Vec<MessageImageAsset>>,
    /// Measured throughput of this settled assistant message, never session totals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<MessageGeneration>,
    /// The paired device that sent this user message through the gateway.
    /// Absent for prompts typed in the agent's own terminal or UI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<MessageOrigin>,
}

/// The device a presented user message came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageOrigin {
    pub device_id: String,
    pub name: String,
}

/// Optional normalized metrics supported by `agent_message_generation_v1`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "scope", rename_all = "snake_case")]
pub enum MessageGeneration {
    Message { tokens_per_second: f64 },
}

/// One image a text part embeds, as the gateway can serve it.
///
/// `src` is the link destination exactly as written in the markdown (or the
/// `<img src>` value), so a client can find it again and swap in `url`. Only
/// sources that resolve to an image file inside the session's directory are
/// listed; anything else -- a web URL, a data URI, a path outside the
/// directory, a file that is not an image -- is absent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MessageImageAsset {
    pub src: String,
    pub asset_id: String,
    /// Gateway-relative: `/api/assets/{asset_id}/content`.
    pub url: String,
    pub mime: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// Optional derivatives; `url` remains the original for legacy save/copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumbnail_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_url: Option<String>,
    /// Lazy authenticated fixed-version descriptor, not image bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// No authorized original URL was established. `url` is empty, not a
    /// fabricated endpoint; the original source remains in attachments/content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
}

impl MessageImageAsset {
    pub(crate) fn unavailable(source: &str, reason: &str) -> Self {
        Self {
            src: if source.starts_with("data:") {
                String::new()
            } else {
                source.into()
            },
            asset_id: String::new(),
            url: String::new(),
            mime: "application/octet-stream".into(),
            width: None,
            height: None,
            thumbnail_url: None,
            preview_url: None,
            download_url: None,
            version_url: None,
            size: None,
            unavailable_reason: Some(reason.into()),
        }
    }
}

impl TimelineItem {
    /// Message ids are sortable by creation, so `(message_id, ordinal, kind)`
    /// is chronological order without a second timestamp lookup.
    pub fn sort_key(&self) -> (&str, u64, u8, &str) {
        (
            self.message_id.as_str(),
            self.ordinal,
            kind_rank(&self.part),
            self.id.as_str(),
        )
    }
}

/// Timeline item ids, shared by the streaming path and the refetch path so the
/// two never produce two rows for one part.
pub fn text_item_id(message_id: &str, ordinal: u64) -> String {
    format!("{message_id}:t{ordinal}")
}

pub fn reasoning_item_id(message_id: &str, ordinal: u64) -> String {
    format!("{message_id}:r{ordinal}")
}

pub fn tool_item_id(message_id: &str, tool_call_id: &str) -> String {
    format!("{message_id}:tool:{tool_call_id}")
}

pub fn part_item_id(message_id: &str, ordinal: u64) -> String {
    format!("{message_id}:p{ordinal}")
}

/// How one [`TimelineItem`] participates in folded timeline pagination.
///
/// Mirrors the client-side tool-call grouping contract shared by Muqun App and
/// Desktop: every contiguous run of agent activity (`Tool` except user-facing
/// questions, `Reasoning`, `Shell`, `Diff`, `Todo`) between two messages folds
/// into a single visible row, so history windows and pages count *visible
/// blocks* rather than letting 40+ tool calls collapse an entire page into a
/// single line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimelineDisplayClass {
    /// A message, user question, compaction boundary, or standalone notice:
    /// occupies one visible row and ends any adjacent activity run.
    Standalone,
    /// Agent tool activity or reasoning: an entire contiguous run occupies one
    /// visible row.
    Activity,
    /// Empty text spacers, duplicate `shell_${id}` event mirrors, and approval
    /// or form records rendered on dedicated surfaces: occupies zero rows and
    /// neither starts nor splits an activity run.
    Invisible,
}

fn is_question_tool_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "question" | "ask" | "askuserquestion" | "ask_user_question" | "ask_question"
    ) || lower.ends_with("__askuserquestion")
        || lower.ends_with("__ask_user_question")
        || lower.ends_with(".ask_question")
}

pub fn display_class(item: &TimelineItem) -> TimelineDisplayClass {
    if item.role == TimelineRole::User {
        return match &item.part {
            AgentPart::Text { text }
                if text.trim().is_empty()
                    && item.attachments.as_ref().is_none_or(Vec::is_empty)
                    && item.image_assets.as_ref().is_none_or(Vec::is_empty) =>
            {
                TimelineDisplayClass::Invisible
            }
            _ => TimelineDisplayClass::Standalone,
        };
    }
    match &item.part {
        AgentPart::Text { text } => {
            if text.trim().is_empty()
                && item.attachments.as_ref().is_none_or(Vec::is_empty)
                && item.image_assets.as_ref().is_none_or(Vec::is_empty)
            {
                TimelineDisplayClass::Invisible
            } else {
                TimelineDisplayClass::Standalone
            }
        }
        AgentPart::Reasoning { .. } | AgentPart::Diff { .. } | AgentPart::Todo { .. } => {
            TimelineDisplayClass::Activity
        }
        AgentPart::Shell { shell_id, .. } => {
            let mirror_id = format!("shell_{shell_id}");
            if item.id == mirror_id && item.message_id == mirror_id {
                TimelineDisplayClass::Invisible
            } else {
                TimelineDisplayClass::Activity
            }
        }
        AgentPart::Tool(call) => {
            if is_question_tool_name(&call.name) {
                TimelineDisplayClass::Standalone
            } else {
                TimelineDisplayClass::Activity
            }
        }
        AgentPart::Approval { .. } | AgentPart::Form { .. } => TimelineDisplayClass::Invisible,
        _ => TimelineDisplayClass::Standalone,
    }
}

/// Count how many visible rows `items` (in chronological or reverse order)
/// render into once contiguous [`TimelineDisplayClass::Activity`] runs fold.
pub fn count_visible_blocks<'a>(items: impl IntoIterator<Item = &'a TimelineItem>) -> usize {
    let mut blocks = 0usize;
    let mut in_activity = false;
    for item in items {
        match display_class(item) {
            TimelineDisplayClass::Invisible => {}
            TimelineDisplayClass::Activity => {
                if !in_activity {
                    blocks += 1;
                    in_activity = true;
                }
            }
            TimelineDisplayClass::Standalone => {
                in_activity = false;
                blocks += 1;
            }
        }
    }
    blocks
}

/// Soft byte ceiling when starting another older block in a window or page,
/// keeping payloads fast to seal/decrypt and parse on mobile clients.
pub const SOFT_MAX_SLICE_BYTES: usize = 2 * 1024 * 1024;
/// Hard byte ceiling while keeping a contiguous [`TimelineDisplayClass::Activity`]
/// run whole, staying well under the 16 MiB `/api/ws` history frame limit.
pub const HARD_MAX_SLICE_BYTES: usize = 4 * 1024 * 1024;

fn json_wire_bytes(value: &serde_json::Value) -> usize {
    use serde_json::Value;
    match value {
        Value::Null => 4,
        Value::Bool(_) => 5,
        Value::Number(_) => 16,
        Value::String(text) => text.len().saturating_add(8),
        Value::Array(items) => items.iter().fold(2usize, |acc, entry| {
            acc.saturating_add(json_wire_bytes(entry)).saturating_add(1)
        }),
        Value::Object(map) => map.iter().fold(2usize, |acc, (k, v)| {
            acc.saturating_add(k.len())
                .saturating_add(json_wire_bytes(v))
                .saturating_add(6)
        }),
    }
}

/// Fast, allocation-free upper-bound estimate of one [`TimelineItem`]'s JSON
/// wire footprint so history windows and pages never exceed socket budgets.
pub fn item_wire_bytes(item: &TimelineItem) -> usize {
    let part_bytes = match &item.part {
        AgentPart::Text { text }
        | AgentPart::Reasoning { text, .. }
        | AgentPart::Status { text } => text.len(),
        AgentPart::System { text, description } | AgentPart::Synthetic { text, description } => {
            text.len() + description.as_deref().map_or(0, str::len)
        }
        AgentPart::Skill {
            skill, name, text, ..
        } => skill.len() + name.len() + text.len() + 32,
        AgentPart::Tool(call) => {
            call.id.len()
                + call.name.len()
                + call.title.as_deref().map_or(0, str::len)
                + call.error.as_ref().map_or(0, |e| e.message.len() + 32)
                + call.input_partial.as_deref().map_or(0, str::len)
                + json_wire_bytes(&call.input)
                + call.output.as_ref().map_or(0, json_wire_bytes)
                + call.content.as_ref().map_or(0, json_wire_bytes)
                + call.metadata.as_ref().map_or(0, json_wire_bytes)
                + 128
        }
        AgentPart::Shell {
            command, output, ..
        } => command.len() + output.as_deref().map_or(0, str::len) + 64,
        AgentPart::Diff { file, diff, .. } => file.len() + diff.len() + 64,
        AgentPart::Todo { items } => items.iter().map(|t| t.text.len() + 24).sum::<usize>() + 32,
        AgentPart::Compaction {
            summary, recent, ..
        } => summary.as_deref().map_or(0, str::len) + recent.as_deref().map_or(0, str::len) + 64,
        AgentPart::LocationSwitched {
            directory,
            previous,
        } => directory.len() + previous.as_deref().map_or(0, str::len) + 32,
        _ => 256,
    };
    let attachments_bytes = item
        .attachments
        .as_ref()
        .map_or(0, |list| list.iter().map(|p| p.len() + 4).sum());
    256usize
        .saturating_add(item.id.len())
        .saturating_add(item.message_id.len())
        .saturating_add(part_bytes)
        .saturating_add(attachments_bytes)
}

pub fn slice_wire_bytes<'a>(items: impl IntoIterator<Item = &'a TimelineItem>) -> usize {
    items.into_iter().fold(0usize, |acc, item| {
        acc.saturating_add(item_wire_bytes(item))
    })
}

/// Take up to `target_blocks` visible rows from a newest-first iterator,
/// keeping any included contiguous [`TimelineDisplayClass::Activity`] run whole
/// until bounded by `max_raw_rows` or [`HARD_MAX_SLICE_BYTES`] (and stopping
/// between blocks at [`SOFT_MAX_SLICE_BYTES`]), returning the slice in
/// chronological (oldest-first) order. Always includes at least one item when
/// non-empty so pagination cursors strictly advance.
pub fn take_newest_blocks<'a>(
    newest_first: impl IntoIterator<Item = &'a TimelineItem>,
    target_blocks: usize,
    max_raw_rows: usize,
) -> Vec<&'a TimelineItem> {
    if target_blocks == 0 || max_raw_rows == 0 {
        return Vec::new();
    }
    let mut picked = Vec::new();
    let mut blocks = 0usize;
    let mut bytes = 0usize;
    let mut in_activity = false;
    for item in newest_first {
        if picked.len() >= max_raw_rows {
            break;
        }
        let next_bytes = bytes.saturating_add(item_wire_bytes(item));
        match display_class(item) {
            TimelineDisplayClass::Invisible => {
                if blocks >= target_blocks && !in_activity {
                    break;
                }
                let ceiling = if in_activity {
                    HARD_MAX_SLICE_BYTES
                } else {
                    SOFT_MAX_SLICE_BYTES
                };
                if !picked.is_empty() && next_bytes > ceiling {
                    break;
                }
                bytes = next_bytes;
                picked.push(item);
            }
            TimelineDisplayClass::Activity => {
                if in_activity {
                    if !picked.is_empty() && next_bytes > HARD_MAX_SLICE_BYTES {
                        break;
                    }
                    bytes = next_bytes;
                    picked.push(item);
                } else if blocks < target_blocks {
                    if !picked.is_empty() && next_bytes > SOFT_MAX_SLICE_BYTES {
                        break;
                    }
                    blocks += 1;
                    in_activity = true;
                    bytes = next_bytes;
                    picked.push(item);
                } else {
                    break;
                }
            }
            TimelineDisplayClass::Standalone => {
                in_activity = false;
                if blocks >= target_blocks {
                    break;
                }
                if !picked.is_empty() && next_bytes > SOFT_MAX_SLICE_BYTES {
                    break;
                }
                blocks += 1;
                bytes = next_bytes;
                picked.push(item);
            }
        }
    }
    picked.reverse();
    picked
}

/// Trim an oldest-first `Vec<TimelineItem>` in place to its newest
/// `target_blocks` visible rows (bounded by `max_raw_rows`).
pub fn trim_to_newest_blocks(
    items: &mut Vec<TimelineItem>,
    target_blocks: usize,
    max_raw_rows: usize,
) {
    if target_blocks == 0 || items.is_empty() {
        return;
    }
    let keep_len = take_newest_blocks(items.iter().rev(), target_blocks, max_raw_rows).len();
    if items.len() > keep_len {
        items.drain(..items.len() - keep_len);
    }
}

#[cfg(test)]
mod display_block_tests {
    use super::*;
    use serde_json::json;

    fn msg(idx: usize, role: TimelineRole, text: &str) -> TimelineItem {
        TimelineItem {
            id: format!("m-{idx:04}"),
            message_id: format!("m-{idx:04}"),
            role,
            part: AgentPart::Text { text: text.into() },
            seq: idx as u64,
            updated_ms: 1,
            ordinal: 0,
            attachments: None,
            image_assets: None,
            generation: None,
            origin: None,
        }
    }

    fn tool(idx: usize, name: &str) -> TimelineItem {
        TimelineItem {
            id: format!("t-{idx:04}"),
            message_id: format!("m-{idx:04}"),
            role: TimelineRole::Assistant,
            part: AgentPart::Tool(ToolCall {
                id: format!("call-{idx}"),
                name: name.into(),
                title: None,
                input: json!({}),
                output: None,
                content: None,
                metadata: None,
                state: ToolCallStatus::Completed,
                status: ToolCallStatus::Completed,
                error: None,
                child_session_id: None,
                background: false,
                input_partial: None,
                truncated: false,
                time: ToolTime::default(),
            }),
            seq: idx as u64,
            updated_ms: 1,
            ordinal: 0,
            attachments: None,
            image_assets: None,
            generation: None,
            origin: None,
        }
    }

    fn thought(idx: usize) -> TimelineItem {
        TimelineItem {
            id: format!("r-{idx:04}"),
            message_id: format!("m-{idx:04}"),
            role: TimelineRole::Assistant,
            part: AgentPart::Reasoning {
                text: "thinking".into(),
                duration_ms: None,
            },
            seq: idx as u64,
            updated_ms: 1,
            ordinal: 0,
            attachments: None,
            image_assets: None,
            generation: None,
            origin: None,
        }
    }

    #[test]
    fn heavy_tool_call_run_counts_as_single_block_and_keeps_group_intact() {
        let mut items = Vec::new();
        let mut idx = 0;
        for turn in 0..5 {
            items.push(msg(idx, TimelineRole::User, &format!("prompt {turn}")));
            idx += 1;
            for _ in 0..45 {
                items.push(thought(idx));
                idx += 1;
                items.push(tool(idx, "edit_file"));
                idx += 1;
            }
            if turn < 4 {
                items.push(msg(idx, TimelineRole::Assistant, &format!("reply {turn}")));
                idx += 1;
            }
        }
        // 5 turns: 4 completed turns * 3 blocks (prompt + activity + reply) +
        // final in-progress turn * 2 blocks (prompt + 90 activity rows) = 14 blocks.
        assert_eq!(count_visible_blocks(&items), 14);

        // Asking for 5 visible blocks must include the final turn's 90 activity rows,
        // its user prompt, AND the preceding turn's reply, 90 activity rows (unsplit!),
        // and user prompt.
        let window = take_newest_blocks(items.iter().rev(), 5, 800);
        assert_eq!(count_visible_blocks(window.iter().copied()), 5);
        assert_eq!(
            window.first().unwrap().part,
            AgentPart::Text {
                text: "prompt 3".into()
            }
        );

        // Asking for 4 blocks stops right before "prompt 3", keeping turn 3's
        // entire 90-row activity group whole instead of cutting it in half.
        let four = take_newest_blocks(items.iter().rev(), 4, 800);
        assert_eq!(count_visible_blocks(four.iter().copied()), 4);
        assert!(matches!(
            four.first().unwrap().part,
            AgentPart::Reasoning { .. }
        ));
        assert_eq!(four.len(), 90 + 1 + 1 + 90);
    }

    #[test]
    fn question_tools_and_raw_row_caps_preserve_boundaries() {
        let mut items = vec![
            msg(0, TimelineRole::User, "start"),
            tool(1, "read_file"),
            tool(2, "ask_question"),
            tool(3, "edit_file"),
        ];
        // user(1) + read_file(1) + ask_question(1) + edit_file(1) = 4 blocks
        assert_eq!(count_visible_blocks(&items), 4);

        for i in 4..104 {
            items.push(tool(i, "bash"));
        }
        let capped = take_newest_blocks(items.iter().rev(), 40, 50);
        assert_eq!(capped.len(), 50);
    }

    #[test]
    fn byte_budgets_cap_large_tool_pages_and_always_advance_at_least_one_row() {
        let mut items = Vec::new();
        items.push(msg(0, TimelineRole::User, "initial prompt"));
        // 120 tool calls with 64 KiB inputs/outputs (~7.7 MiB total) in one contiguous run.
        for i in 1..=120 {
            let mut row = tool(i, "edit_file");
            if let AgentPart::Tool(ref mut call) = row.part {
                call.input = json!({ "target": "x".repeat(32 * 1024), "replacement": "y".repeat(32 * 1024) });
            }
            items.push(row);
        }
        items.push(msg(121, TimelineRole::Assistant, "done"));

        let page = take_newest_blocks(items.iter().rev(), 80, 600);
        assert!(!page.is_empty());
        assert!(
            page.len() < items.len(),
            "must stop before exceeding HARD_MAX_SLICE_BYTES"
        );
        assert!(slice_wire_bytes(page.iter().copied()) <= HARD_MAX_SLICE_BYTES);

        // Even a single oversized row (> HARD_MAX_SLICE_BYTES) is returned alone so
        // cursor pagination strictly advances instead of stalling on an empty slice.
        let giant = [msg(
            0,
            TimelineRole::Assistant,
            &"z".repeat(HARD_MAX_SLICE_BYTES + 1024),
        )];
        let single = take_newest_blocks(giant.iter().rev(), 80, 600);
        assert_eq!(single.len(), 1);
    }
}
