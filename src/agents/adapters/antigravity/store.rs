//! Read-only views of Antigravity's own store under `~/.gemini/antigravity-cli`:
//! the conversation index (`conversation_summaries.db`) for listing, and one
//! conversation's steps (`conversations/<id>.db`) as retirement evidence.
//! Nothing here starts `agy` or writes to its files.
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::agents::adapters::acp::recovery::NativeSnapshot;
use crate::agents::ports::agent::AgentError;

const MAX_ROWS: usize = 4096;
const MAX_STEPS: usize = 100_000;
const MAX_TITLE_CHARS: usize = 200;
/// `agy`'s step kinds: the user's input and the model's reply.
const USER_INPUT: i64 = 14;
const PLANNER_RESPONSE: i64 = 15;

fn unavailable() -> AgentError {
    AgentError::NotAvailable("Antigravity's conversation store is unreadable".into())
}

fn root() -> Option<PathBuf> {
    Some(dirs::home_dir()?.join(".gemini").join("antigravity-cli"))
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

async fn blocking<T: Send + 'static>(
    stop: &CancellationToken,
    read: impl FnOnce(CancellationToken) -> Result<T, AgentError> + Send + 'static,
) -> Result<T, AgentError> {
    let stop = stop.clone();
    tokio::task::spawn_blocking(move || read(stop))
        .await
        .map_err(|_| unavailable())?
}

fn open(path: &Path) -> Result<rusqlite::Connection, AgentError> {
    use rusqlite::OpenFlags;
    rusqlite::Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|_| unavailable())
}

/// Top-level conversations as ACP `session/list` rows, newest first. Subagent
/// conversations, never-prompted ones and ones without a folder are left out.
pub(super) async fn list(
    directory: Option<&str>,
    stop: &CancellationToken,
) -> Result<Vec<Value>, AgentError> {
    let Some(root) = root() else {
        return Ok(Vec::new());
    };
    let directory = directory.map(str::to_owned);
    blocking(stop, move |stop| {
        list_at(&root, directory.as_deref(), &stop)
    })
    .await
}

pub(super) fn list_at(
    root: &Path,
    directory: Option<&str>,
    stop: &CancellationToken,
) -> Result<Vec<Value>, AgentError> {
    let path = root.join("conversation_summaries.db");
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let db = open(&path)?;
    let mut query = db
        .prepare(
            "SELECT conversation_id, title, preview, workspace_uris,
                    max(strftime('%Y-%m-%dT%H:%M:%fZ', last_modified_time),
                        strftime('%Y-%m-%dT%H:%M:%fZ', last_user_input_time))
             FROM conversation_summaries
             WHERE nesting_depth = 0 AND parent_conversation_id = '' AND step_count > 0
             ORDER BY 5 DESC LIMIT ?1",
        )
        .map_err(|_| unavailable())?;
    let rows = query
        .query_map([MAX_ROWS as i64], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })
        .map_err(|_| unavailable())?;
    let mut sessions = Vec::new();
    for row in rows {
        if stop.is_cancelled() {
            return Err(unavailable());
        }
        let (id, title, preview, workspaces, updated) = row.map_err(|_| unavailable())?;
        let Some(cwd) = first_folder(&workspaces) else {
            continue;
        };
        if !valid_id(&id) || directory.is_some_and(|wanted| wanted != cwd) {
            continue;
        }
        // A task's first prompt ends with the task sentence; a preview
        // title stops before it.
        let title = if title.trim().is_empty() {
            preview
                .split(crate::mcp::inject::TASK_SENTENCE)
                .next()
                .unwrap_or_default()
                .to_owned()
        } else {
            title
        };
        let title: String = title.trim().chars().take(MAX_TITLE_CHARS).collect();
        let mut session = json!({ "sessionId": id, "cwd": cwd });
        if !title.is_empty() {
            session["title"] = json!(title);
        }
        // `agy` writes year 1 for a time it never recorded.
        if let Some(updated) = updated.filter(|time| !time.starts_with("0001-")) {
            session["updatedAt"] = json!(updated);
        }
        sessions.push(session);
    }
    Ok(sessions)
}

/// The first `file://` workspace folder of a JSON array of URIs.
fn first_folder(workspaces: &str) -> Option<String> {
    let uris: Vec<String> = serde_json::from_str(workspaces).ok()?;
    let path = uris.first()?.strip_prefix("file://")?;
    let path = path.strip_prefix("localhost").unwrap_or(path);
    let path = percent_decode(path)?;
    Path::new(&path).is_absolute().then_some(path)
}

fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = std::str::from_utf8(bytes.get(index + 1..index + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out)
        .ok()
        .filter(|path| !path.contains('\0'))
}

/// Fast tail preview of an Antigravity conversation directly from its local
/// SQLite steps database, avoiding the ~2.5s OAuth `authenticate` cold-start
/// delay before showing recent messages.
pub(super) async fn tail_timeline(
    id: &str,
    limit: usize,
    stop: &CancellationToken,
) -> Result<Vec<crate::agents::domain::TimelineItem>, AgentError> {
    if !valid_id(id) {
        return Ok(Vec::new());
    }
    let Some(root) = root() else {
        return Ok(Vec::new());
    };
    let id = id.to_owned();
    blocking(stop, move |stop| {
        Ok(tail_timeline_at(&root, &id, limit, &stop).unwrap_or_default())
    })
    .await
}

pub(super) fn tail_timeline_at(
    root: &Path,
    id: &str,
    limit: usize,
    stop: &CancellationToken,
) -> Result<Vec<crate::agents::domain::TimelineItem>, AgentError> {
    let path = root.join("conversations").join(format!("{id}.db"));
    let stat = std::fs::symlink_metadata(&path).map_err(|_| unavailable())?;
    if !stat.is_file() {
        return Ok(Vec::new());
    }
    let db = open(&path)?;
    let row_limit = (limit.clamp(1, 200) * 2) as i64;
    let mut query = db
        .prepare(
            "SELECT step_type, step_payload FROM steps \
             WHERE step_type IN (?1, ?2) ORDER BY idx DESC LIMIT ?3",
        )
        .map_err(|_| unavailable())?;
    let mut rows: Vec<(i64, Vec<u8>)> = query
        .query_map(
            rusqlite::params![USER_INPUT, PLANNER_RESPONSE, row_limit],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<Vec<u8>>>(1)?.unwrap_or_default(),
                ))
            },
        )
        .map_err(|_| unavailable())?
        .filter_map(Result::ok)
        .collect();
    rows.reverse();
    let mut projection = crate::agents::adapters::acp::mapper::Projection::new(false);
    for (kind, payload) in rows {
        if stop.is_cancelled() {
            break;
        }
        match kind {
            USER_INPUT => {
                if let Some(text) = field_text(&payload, &[19, 2]).filter(|t| !t.is_empty()) {
                    let _ = projection.update(&json!({
                        "sessionUpdate": "user_message_chunk",
                        "content": { "type": "text", "text": text },
                    }));
                }
            }
            PLANNER_RESPONSE => {
                if let Some(text) = field_text(&payload, &[20, 1]).filter(|t| !t.is_empty()) {
                    let _ = projection.update(&json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": text },
                    }));
                }
            }
            _ => {}
        }
    }
    let mut items = projection.timeline();
    if limit > 0 && items.len() > limit {
        items.drain(..items.len() - limit);
    }
    Ok(items)
}

/// One entry per user turn: its text, then each reply's text and every
/// step's kind. The last reply's text is what the live stream showed last.
pub(super) async fn recovery_snapshot(
    id: &str,
    stop: &CancellationToken,
) -> Result<NativeSnapshot, AgentError> {
    if !valid_id(id) {
        return Err(unavailable());
    }
    let root = root().ok_or_else(unavailable)?;
    let id = id.to_owned();
    blocking(stop, move |stop| snapshot_at(&root, &id, &stop)).await
}

/// When conversation `id`'s steps were last written, for idle retirement.
pub(super) fn store_modified(id: &str) -> Option<std::time::SystemTime> {
    if !valid_id(id) {
        return None;
    }
    let path = root()?.join("conversations").join(format!("{id}.db"));
    crate::agents::adapters::acp::idle::sqlite_modified(&path)
}

const MAX_TRANSCRIPT_BYTES: u64 = 128 * 1024 * 1024;
const MAX_TRANSCRIPT_LINE_BYTES: usize = 2 * 1024 * 1024;

/// Recover cumulative session token counts (`input_tokens`, `output_tokens`,
/// `cache_read_tokens`, and optional cache-write / thought counters) from
/// `~/.gemini/antigravity-cli/brain/<id>/.system_generated/logs/transcript.jsonl`
/// so reopened Antigravity sessions retain full session token statistics across
/// Gateway restarts.
pub(super) async fn transcript_usage(
    id: &str,
) -> Result<Option<crate::agents::domain::TokensUsage>, AgentError> {
    if !valid_id(id) {
        return Ok(None);
    }
    let Some(root) = root() else {
        return Ok(None);
    };
    let id = id.to_owned();
    Ok(
        tokio::task::spawn_blocking(move || transcript_usage_at(&root, &id))
            .await
            .ok()
            .flatten(),
    )
}

pub(super) fn transcript_usage_at(
    root: &Path,
    id: &str,
) -> Option<crate::agents::domain::TokensUsage> {
    use std::collections::BTreeMap;
    use std::io::{BufRead as _, Read as _};

    if !valid_id(id) {
        return None;
    }
    let path = root
        .join("brain")
        .join(id)
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl");

    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(&path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_TRANSCRIPT_BYTES {
        return None;
    }

    #[derive(Default)]
    struct StepTokens {
        input: u64,
        output: u64,
        reasoning: Option<u64>,
        cache_read: Option<u64>,
        cache_write: Option<u64>,
    }

    let mut by_step: BTreeMap<u64, StepTokens> = BTreeMap::new();
    let mut unindexed_seq: u64 = u64::MAX / 2;
    let mut reader = std::io::BufReader::new(file);
    let mut buf = Vec::new();
    let mut line_count = 0usize;

    while line_count < MAX_STEPS {
        buf.clear();
        let n = std::io::Read::by_ref(&mut reader)
            .take(MAX_TRANSCRIPT_LINE_BYTES as u64 + 1)
            .read_until(b'\n', &mut buf)
            .ok()?;
        if n == 0 {
            break;
        }
        line_count += 1;
        if buf.len() > MAX_TRANSCRIPT_LINE_BYTES {
            // Drain remainder of oversized line without allocating unboundedly.
            let mut sink = [0u8; 4096];
            while !buf.ends_with(b"\n") {
                let r = std::io::Read::read(&mut reader, &mut sink).ok()?;
                if r == 0 {
                    break;
                }
                if let Some(pos) = sink[..r].iter().position(|&b| b == b'\n') {
                    let _ = pos;
                    break;
                }
            }
            continue;
        }
        let Ok(line) = std::str::from_utf8(&buf) else {
            continue;
        };
        if !line.contains("input_tokens") && !line.contains("output_tokens") {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if val.get("type").and_then(Value::as_str) != Some("PLANNER_RESPONSE") {
            continue;
        }
        let input = val.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
        let output = val
            .get("output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let reasoning = val
            .get("thought_tokens")
            .or_else(|| val.get("thinking_tokens"))
            .or_else(|| val.get("reasoning_tokens"))
            .and_then(Value::as_u64);
        let cache_read = val.get("cache_read_tokens").and_then(Value::as_u64);
        let cache_write = val
            .get("cache_write_tokens")
            .or_else(|| val.get("cache_creation_tokens"))
            .and_then(Value::as_u64);

        if input == 0
            && output == 0
            && reasoning.is_none()
            && cache_read.is_none()
            && cache_write.is_none()
        {
            continue;
        }
        let key = val
            .get("step_index")
            .and_then(Value::as_u64)
            .unwrap_or_else(|| {
                unindexed_seq += 1;
                unindexed_seq
            });
        by_step.insert(
            key,
            StepTokens {
                input,
                output,
                reasoning,
                cache_read,
                cache_write,
            },
        );
    }

    if by_step.is_empty() {
        return None;
    }

    let mut total = crate::agents::domain::TokensUsage::default();
    let add_opt = |slot: &mut Option<u64>, val: Option<u64>| {
        if let Some(v) = val {
            *slot = Some(slot.unwrap_or(0).saturating_add(v));
        }
    };
    for step in by_step.values() {
        total.input = total.input.saturating_add(step.input);
        total.output = total.output.saturating_add(step.output);
        add_opt(&mut total.reasoning, step.reasoning);
        add_opt(&mut total.cache_read, step.cache_read);
        add_opt(&mut total.cache_write, step.cache_write);
    }
    Some(total)
}

pub(super) fn snapshot_at(
    root: &Path,
    id: &str,
    stop: &CancellationToken,
) -> Result<NativeSnapshot, AgentError> {
    let path = root.join("conversations").join(format!("{id}.db"));
    let stat = std::fs::symlink_metadata(&path).map_err(|_| unavailable())?;
    if !stat.is_file() {
        return Err(unavailable());
    }
    let db = open(&path)?;
    let mut query = db
        .prepare("SELECT step_type, step_payload FROM steps ORDER BY idx LIMIT ?1")
        .map_err(|_| unavailable())?;
    let rows = query
        .query_map([MAX_STEPS as i64 + 1], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, Option<Vec<u8>>>(1)?))
        })
        .map_err(|_| unavailable())?;
    let mut snapshot = NativeSnapshot::empty(id);
    let mut turn: Option<(String, Vec<Value>, Vec<i64>)> = None;
    let mut count = 0;
    for row in rows {
        count += 1;
        if stop.is_cancelled() || count > MAX_STEPS {
            return Err(unavailable());
        }
        let (kind, payload) = row.map_err(|_| unavailable())?;
        let payload = payload.unwrap_or_default();
        if kind == USER_INPUT {
            let text = field_text(&payload, &[19, 2]).ok_or_else(unavailable)?;
            if let Some(done) = turn.take() {
                snapshot.entries.push(entry(done));
            }
            snapshot.last_user = Some(text.clone());
            snapshot.last_assistant = None;
            turn = Some((text, Vec::new(), vec![kind]));
            continue;
        }
        // Steps before the first user input are setup, not conversation.
        let Some((_, replies, kinds)) = turn.as_mut() else {
            continue;
        };
        kinds.push(kind);
        if kind == PLANNER_RESPONSE {
            let text = field_text(&payload, &[20, 1]).unwrap_or_default();
            if !text.is_empty() {
                snapshot.last_assistant = Some(text.clone());
                replies.push(json!(text));
            }
        }
    }
    if let Some(done) = turn {
        snapshot.entries.push(entry(done));
    }
    Ok(snapshot)
}

fn entry((user, replies, kinds): (String, Vec<Value>, Vec<i64>)) -> Value {
    json!({ "user": user, "replies": replies, "steps": kinds })
}

/// The UTF-8 string at a path of length-delimited protobuf fields, taking the
/// first occurrence at each level.
fn field_text(message: &[u8], path: &[u64]) -> Option<String> {
    let (&wanted, rest) = path.split_first()?;
    let mut bytes = message;
    while !bytes.is_empty() {
        let key = varint(&mut bytes)?;
        let (number, wire) = (key >> 3, key & 7);
        let value = match wire {
            0 => {
                varint(&mut bytes)?;
                None
            }
            1 => {
                take(&mut bytes, 8)?;
                None
            }
            2 => {
                let len = usize::try_from(varint(&mut bytes)?).ok()?;
                Some(take(&mut bytes, len)?)
            }
            5 => {
                take(&mut bytes, 4)?;
                None
            }
            _ => return None,
        };
        if number == wanted {
            let value = value?;
            return if rest.is_empty() {
                String::from_utf8(value.to_vec()).ok()
            } else {
                field_text(value, rest)
            };
        }
    }
    None
}

fn take<'a>(bytes: &mut &'a [u8], len: usize) -> Option<&'a [u8]> {
    if bytes.len() < len {
        return None;
    }
    let (head, tail) = bytes.split_at(len);
    *bytes = tail;
    Some(head)
}

fn varint(bytes: &mut &[u8]) -> Option<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let (&byte, tail) = bytes.split_first()?;
        *bytes = tail;
        value |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Some(value);
        }
    }
    None
}
