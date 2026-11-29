//! How the timeline folds the agent's tool activity: every run of tool calls
//! (and the thinking between them) between two messages reads as one line
//! showing its newest call and how many it holds, so the owner's and the
//! agent's words stay the main thing on screen. A folded group still shows
//! what needs the owner: a call waiting for approval, failures, pictures.

use muqun_gateway::agents::{AgentPart, PermissionRequest, TimelineItem, ToolCall, ToolCallStatus};

use super::tool_view::{self as tv, ToolKind};

/// One row of the timeline list: an item, or a run of activity items
/// `start..end` between two messages, folded under a summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Block {
    Item(usize),
    Group { start: usize, end: usize },
}

/// A tool call's family, as the summary counts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    Read,
    Edit,
    Run,
    Search,
    Web,
    Subagent,
    Other,
    /// Thinking between calls: folded with them, not counted.
    Thought,
}

/// The kind of a call, as the timeline draws it (ACP names a shell call by
/// its category, `execute`).
pub fn tool_kind(call: &ToolCall) -> ToolKind {
    let kind = tv::classify(&call.name);
    if kind == ToolKind::Execute
        && tv::input_record(call).is_some_and(|r| r.contains_key("command"))
    {
        ToolKind::Shell
    } else {
        kind
    }
}

fn family_of(kind: ToolKind) -> Family {
    match kind {
        ToolKind::Read => Family::Read,
        ToolKind::Edit | ToolKind::Write | ToolKind::Patch => Family::Edit,
        ToolKind::Shell => Family::Run,
        ToolKind::Glob | ToolKind::Grep | ToolKind::Search => Family::Search,
        ToolKind::Web | ToolKind::Browser => Family::Web,
        ToolKind::Subagent => Family::Subagent,
        _ => Family::Other,
    }
}

/// The family a call counts as in a group's summary; `None` for what is not
/// activity (words, approvals, questions, notices).
pub fn family(item: &TimelineItem) -> Option<Family> {
    if class(item) != Class::Activity {
        return None;
    }
    match &item.part {
        AgentPart::Reasoning { .. } => Some(Family::Thought),
        AgentPart::Shell { .. } => Some(Family::Run),
        AgentPart::Diff { .. } => Some(Family::Edit),
        AgentPart::Tool(call) if tv::muqun(call).is_none() => Some(family_of(tool_kind(call))),
        _ => Some(Family::Other),
    }
}

/// An item that draws nothing: a text part with no words and no picture
/// (Codex leaves these between turns).
pub fn invisible(item: &TimelineItem) -> bool {
    match &item.part {
        AgentPart::Text { text } => {
            text.trim().is_empty()
                && item.attachments.as_ref().is_none_or(Vec::is_empty)
                && item.image_assets.as_ref().is_none_or(Vec::is_empty)
        }
        _ => false,
    }
}

/// How an item takes part in grouping. Decided only from what an item is
/// (its part, role and tool name), never from how its call is going, so a
/// call streaming, finishing, failing or attaching a picture never re-splits
/// the list: a group keeps its identity while it grows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// The owner's or the agent's words: they end a group.
    Message,
    /// A tool call, a command, a change, thinking, a checklist: grouped.
    Activity,
    /// Its own row, which also ends a group: a question to the owner, an
    /// approval or form record, a notice (compaction, model switch, …).
    Standalone,
    /// Draws nothing and changes nothing.
    Invisible,
}

pub fn class(item: &TimelineItem) -> Class {
    if invisible(item) {
        return Class::Invisible;
    }
    match &item.part {
        AgentPart::Text { .. } => Class::Message,
        AgentPart::Reasoning { .. }
        | AgentPart::Shell { .. }
        | AgentPart::Diff { .. }
        | AgentPart::Todo { .. } => Class::Activity,
        AgentPart::Tool(call) if tool_kind(call) == ToolKind::Question => Class::Standalone,
        AgentPart::Tool(_) => Class::Activity,
        _ => Class::Standalone,
    }
}

/// What appending one item did to the list's rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// No row changed.
    Quiet,
    /// The last group took the item in: same row, same key.
    Grew,
    /// A new row.
    Added,
}

/// The grouping state at the end of the list, so an appended item costs
/// O(1): every run of activity between two messages is one
/// [`Block::Group`], even a run of one (its key never changes as it grows).
#[derive(Debug, Clone, Default)]
pub struct Fold {
    /// The run still open at the end: its block and its visible members.
    run: Option<(usize, usize)>,
}

impl Fold {
    /// Fold item `i` in. `hidden` rows (a prompt still in the inbox) end a
    /// group but get no row; `grouping` off gives every item its own row.
    pub fn push(
        &mut self,
        blocks: &mut Vec<Block>,
        item: &TimelineItem,
        i: usize,
        grouping: bool,
        hidden: bool,
    ) -> Step {
        let class = if hidden { Class::Message } else { class(item) };
        match class {
            Class::Invisible => match self.run {
                Some((b, _)) => {
                    if let Block::Group { end, .. } = &mut blocks[b] {
                        *end = i + 1;
                    }
                    Step::Grew
                }
                None => Step::Quiet,
            },
            Class::Activity if grouping => match self.run.as_mut() {
                Some((b, members)) => {
                    if let Block::Group { end, .. } = &mut blocks[*b] {
                        *end = i + 1;
                    }
                    *members += 1;
                    Step::Grew
                }
                None => {
                    blocks.push(Block::Group {
                        start: i,
                        end: i + 1,
                    });
                    self.run = Some((blocks.len() - 1, 1));
                    Step::Added
                }
            },
            _ => {
                self.run = None;
                if hidden {
                    Step::Quiet
                } else {
                    blocks.push(Block::Item(i));
                    Step::Added
                }
            }
        }
    }

    /// Visible members of the group still open at the end (0: none open).
    pub fn members(&self) -> usize {
        self.run.map_or(0, |(_, n)| n)
    }
}

/// The list's rows, from scratch: runs of activity between messages fold
/// into groups (see [`Fold`]). Invisible items get no row.
pub fn blocks(
    items: &[TimelineItem],
    grouping: bool,
    hidden: impl Fn(&TimelineItem) -> bool,
) -> (Vec<Block>, Fold) {
    let mut out = Vec::new();
    let mut fold = Fold::default();
    for (i, item) in items.iter().enumerate() {
        fold.push(&mut out, item, i, grouping, hidden(item));
    }
    (out, fold)
}

/// What a group did, for its summary line. Offsets are into the group.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Summary {
    pub read: usize,
    pub edited: usize,
    pub ran: usize,
    pub searched: usize,
    pub web: usize,
    pub subagents: usize,
    pub other: usize,
    pub failed: usize,
    /// The last call still running, if any.
    pub running: Option<usize>,
    /// Rows the group would draw open (calls and thoughts).
    pub members: usize,
    /// Calls, not thoughts: the count the summary line names.
    pub calls: usize,
    /// The newest row: what the folded line shows.
    pub latest: Option<usize>,
    pub first_failed: Option<usize>,
    /// Calls carrying a picture or presented files: kept in view folded.
    pub media: Vec<usize>,
    /// First start and last finish of the calls, when they say.
    pub span: Option<(u64, u64)>,
    /// Lines the group's changes add and remove (filled by the timeline,
    /// which holds the parsed diffs).
    pub added: usize,
    pub removed: usize,
}

impl Summary {
    /// How long the group took, once every call has finished.
    pub fn elapsed_ms(&self) -> Option<u64> {
        if self.running.is_some() {
            return None;
        }
        self.span.map(|(a, b)| b.saturating_sub(a))
    }
}

/// Whether a row shows a picture or presented files of its own.
pub fn has_media(item: &TimelineItem) -> bool {
    match &item.part {
        AgentPart::Tool(call) => {
            !super::media::tool_image_refs(call).is_empty()
                || item.image_assets.as_ref().is_some_and(|a| !a.is_empty())
                || tv::muqun(call).is_some_and(|m| !m.files.is_empty())
        }
        _ => false,
    }
}

/// The rows of a folded group the owner must still see, as offsets in
/// order: calls showing a picture or presented files, and the call waiting
/// for approval ([`awaiting`]).
pub fn surfaced(summary: &Summary, awaiting: Option<usize>) -> Vec<usize> {
    let mut out = summary.media.clone();
    if let Some(at) = awaiting.filter(|at| !out.contains(at)) {
        out.push(at);
        out.sort_unstable();
    }
    out
}

/// The call in `items` an open permission request is for. `tail`: the group
/// is the session's last, where a request that names no call belongs to the
/// newest call still under way.
pub fn awaiting(
    items: &[TimelineItem],
    waiting: &[PermissionRequest],
    tail: bool,
) -> Option<usize> {
    if waiting.is_empty() {
        return None;
    }
    let named = items.iter().position(|item| match &item.part {
        AgentPart::Tool(call) => waiting.iter().any(|p| {
            p.source_tool_call_id
                .as_deref()
                .is_some_and(|id| id == call.id || id == item.id)
        }),
        _ => false,
    });
    named.or_else(|| {
        (tail && waiting.iter().any(|p| p.source_tool_call_id.is_none()))
            .then(|| items.iter().rposition(running))
            .flatten()
    })
}

/// Whether a call ended badly: failed, or a command that exited non-zero.
pub fn failed(item: &TimelineItem) -> bool {
    match &item.part {
        AgentPart::Tool(call) => {
            if call.state == ToolCallStatus::Failed {
                return true;
            }
            if tool_kind(call) == ToolKind::Shell {
                let out = tv::output_text(call);
                return tv::shell_exit(call, &out).is_some_and(|c| c != 0)
                    || tv::shell_timed_out(call);
            }
            false
        }
        AgentPart::Shell { exit, status, .. } => {
            status != "running" && status != "pending" && exit.is_some_and(|e| e != 0.0)
        }
        _ => false,
    }
}

/// Whether a call is still under way (as the row says; a stopped session's
/// pending call is the caller's to word).
pub fn running(item: &TimelineItem) -> bool {
    match &item.part {
        AgentPart::Tool(call) => tv::pending(call.state),
        AgentPart::Shell { status, .. } => status == "running" || status == "pending",
        _ => false,
    }
}

/// Count a group's rows for its summary. Edits count files.
pub fn summarize(items: &[TimelineItem]) -> Summary {
    let mut s = Summary::default();
    let mut edited: Vec<String> = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let Some(family) = family(item) else {
            continue;
        };
        s.members += 1;
        s.latest = Some(i);
        match family {
            Family::Read => s.read += 1,
            Family::Run => s.ran += 1,
            Family::Search => s.searched += 1,
            Family::Web => s.web += 1,
            Family::Subagent => s.subagents += 1,
            Family::Other => s.other += 1,
            Family::Thought => {}
            Family::Edit => {
                let path = match &item.part {
                    AgentPart::Diff { file, .. } => file.clone(),
                    AgentPart::Tool(call) => {
                        tv::target(tool_kind(call), tv::input_record(call).as_ref())
                    }
                    _ => String::new(),
                };
                if path.is_empty() || !edited.contains(&path) {
                    edited.push(path);
                }
            }
        }
        if family != Family::Thought {
            s.calls += 1;
        }
        if failed(item) {
            s.failed += 1;
            s.first_failed.get_or_insert(i);
        }
        if running(item) {
            s.running = Some(i);
        }
        if has_media(item) {
            s.media.push(i);
        }
        if let AgentPart::Tool(call) = &item.part {
            let start = call.time.ran.or(call.time.created);
            if let (Some(a), Some(b)) = (start, call.time.completed) {
                s.span = Some(match s.span {
                    Some((x, y)) => (x.min(a), y.max(b)),
                    None => (a, b),
                });
            }
        }
    }
    s.edited = edited.len();
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use muqun_gateway::agents::TimelineRole;
    use serde_json::json;

    fn item(id: &str, part: serde_json::Value) -> TimelineItem {
        serde_json::from_value(json!({
            "id": id, "message_id": id, "role": "assistant", "seq": 0, "updated_ms": 0,
            "ordinal": 0, "part": part,
        }))
        .unwrap()
    }

    fn tool(
        id: &str,
        name: &str,
        input: serde_json::Value,
        extra: serde_json::Value,
    ) -> TimelineItem {
        let mut part = json!({ "type": "tool", "id": id, "name": name, "input": input,
            "state": "completed", "status": "completed" });
        for (k, v) in extra.as_object().unwrap() {
            part[k] = v.clone();
        }
        item(id, part)
    }

    fn text(id: &str, body: &str) -> TimelineItem {
        let mut it = item(id, json!({ "type": "text", "text": body }));
        it.role = TimelineRole::Assistant;
        it
    }

    fn grouped(items: &[TimelineItem]) -> Vec<Block> {
        blocks(items, true, |_| false).0
    }

    #[test]
    fn messages_end_groups_and_every_kind_of_call_between_them_is_one_group() {
        let items = vec![
            text("u0", "Fix it."),
            tool("r1", "Read", json!({"file_path": "a.rs"}), json!({})),
            item("th", json!({ "type": "reasoning", "text": "hm" })),
            text("blank", "  "),
            tool(
                "run",
                "bash",
                json!({"command": "cargo test"}),
                json!({"state": "running", "status": "running"}),
            ),
            tool(
                "sub",
                "task",
                json!({"prompt": "Review"}),
                json!({"child_session_id": "child-1"}),
            ),
            tool(
                "img",
                "view_image",
                json!({"path": "/tmp/x.png"}),
                json!({}),
            ),
            text("t1", "Found it."),
            tool("s2", "bash", json!({"command": "ls"}), json!({})),
            tool("q", "question", json!({"questions": []}), json!({})),
            tool("s3", "bash", json!({"command": "ls"}), json!({})),
        ];
        assert_eq!(
            grouped(&items),
            [
                Block::Item(0),
                Block::Group { start: 1, end: 7 },
                Block::Item(7),
                // A run of one is still a group (its key holds as it grows).
                Block::Group { start: 8, end: 9 },
                // A question to the owner stands alone and ends the run.
                Block::Item(9),
                Block::Group { start: 10, end: 11 },
            ]
        );
        // Grouping off: the flat list, every visible row its own.
        assert_eq!(
            blocks(&items, false, |_| false).0,
            [0, 1, 2, 4, 5, 6, 7, 8, 9, 10].map(Block::Item)
        );
    }

    #[test]
    fn a_call_finishing_or_failing_never_reshapes_the_groups() {
        let mut items = vec![
            tool("a", "Read", json!({"file_path": "a.rs"}), json!({})),
            tool(
                "run",
                "bash",
                json!({"command": "cargo test"}),
                json!({"state": "running", "status": "running"}),
            ),
            tool("b", "Read", json!({"file_path": "b.rs"}), json!({})),
        ];
        let before = grouped(&items);
        items[1] = tool(
            "run",
            "bash",
            json!({"command": "cargo test"}),
            json!({"output": "boom", "metadata": {"exit": 101}, "background": true}),
        );
        assert_eq!(grouped(&items), before);
        assert_eq!(before, [Block::Group { start: 0, end: 3 }]);
    }

    #[test]
    fn a_folded_group_counts_its_calls_and_keeps_failures_and_approvals_in_view() {
        let items = vec![
            tool("e1", "edit", json!({"file_path": "a.rs"}), json!({})),
            item("th", json!({ "type": "reasoning", "text": "hm" })),
            tool(
                "s1",
                "bash",
                json!({"command": "cargo test"}),
                json!({"output": "boom", "metadata": {"exit": 101}}),
            ),
            tool(
                "img",
                "view_image",
                json!({"path": "/tmp/x.png"}),
                json!({
                    "content": [{ "type": "image", "uri": "/tmp/x.png", "mimeType": "image/png" }],
                }),
            ),
            tool(
                "s2",
                "bash",
                json!({"command": "git commit"}),
                json!({"state": "pending", "status": "pending"}),
            ),
        ];
        let s = summarize(&items);
        assert_eq!((s.calls, s.members, s.latest), (4, 5, Some(4)));
        assert_eq!((s.failed, s.first_failed), (1, Some(2)));
        assert_eq!(s.running, Some(4));
        let permission = |source: Option<&str>| -> PermissionRequest {
            serde_json::from_value(json!({
                "id": "p", "asid": "a", "action": "bash", "resources": [], "prompt": "",
                "options": [], "source_tool_call_id": source,
            }))
            .unwrap()
        };
        let shown =
            |waiting: &[PermissionRequest], tail| surfaced(&s, awaiting(&items, waiting, tail));
        // Nothing waits: only the picture stays in view.
        assert_eq!(shown(&[], true), [3]);
        // A request naming the call surfaces it, wherever the group is.
        assert_eq!(shown(&[permission(Some("s2"))], false), [3, 4]);
        // One naming no call belongs to the newest call under way, in the
        // session's last group only.
        assert_eq!(shown(&[permission(None)], true), [3, 4]);
        assert_eq!(shown(&[permission(None)], false), [3]);
    }
}
