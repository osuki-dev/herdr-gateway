use std::collections::HashMap;
use std::sync::Arc;

use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Row, Transaction};
use serde::de::DeserializeOwned;
use serde::Serialize;

use super::domain::{
    now_ms, ChildCounts, NoticeTarget, PendingNotice, Task, TaskBinding, TaskChange, TaskEvent,
    TaskFilter, TaskId, TaskPrincipal, TaskState, REPORTED_STATES,
};
use super::ports::{TaskFuture, TaskStore, TaskStoreError};
use crate::platform::store::sqlite::{Migration, SqliteStore};

pub(crate) const MIGRATION: Migration = Migration {
    namespace: "tasks",
    steps: &["
CREATE TABLE tasks(
  id TEXT PRIMARY KEY, kind TEXT NOT NULL, goal TEXT NOT NULL, cwd TEXT,
  binding TEXT NOT NULL, state TEXT NOT NULL, summary TEXT, exit_code INTEGER,
  created_by TEXT NOT NULL, created_ms INTEGER NOT NULL, updated_ms INTEGER NOT NULL, seq INTEGER NOT NULL);
CREATE INDEX tasks_by_state ON tasks(state, updated_ms DESC);
CREATE INDEX tasks_by_owner ON tasks(created_by, updated_ms DESC);
CREATE TABLE task_events(task_id TEXT NOT NULL, seq INTEGER NOT NULL, at_ms INTEGER NOT NULL,
  from_state TEXT, to_state TEXT NOT NULL, source TEXT NOT NULL, note TEXT, PRIMARY KEY(task_id, seq));
CREATE TABLE tasks_seq(id INTEGER PRIMARY KEY CHECK(id = 1), value INTEGER NOT NULL);
INSERT INTO tasks_seq(id, value) VALUES(1, 0);
", "
ALTER TABLE tasks ADD COLUMN parent_task_id TEXT;
ALTER TABLE tasks ADD COLUMN origin TEXT NOT NULL DEFAULT 'mcp';
ALTER TABLE tasks ADD COLUMN label TEXT;
ALTER TABLE tasks ADD COLUMN requester_name TEXT;
CREATE INDEX tasks_by_parent ON tasks(parent_task_id, state);
CREATE INDEX tasks_by_asid ON tasks(json_extract(binding, '$.asid'));
", "
CREATE INDEX tasks_device_cwd ON tasks(created_by, origin, created_ms DESC) WHERE cwd IS NOT NULL;
", "
ALTER TABLE tasks ADD COLUMN session_title TEXT;
", "
ALTER TABLE tasks ADD COLUMN mentions TEXT;
", "
ALTER TABLE tasks ADD COLUMN client_ref TEXT;
", "
ALTER TABLE tasks ADD COLUMN requester_server_id TEXT;
", "
CREATE TABLE task_notices(task_id TEXT PRIMARY KEY, target TEXT NOT NULL,
  told_state TEXT, delivered_to_parent_ms INTEGER);
", "
ALTER TABLE task_notices ADD COLUMN told_seq INTEGER;
UPDATE task_notices SET told_seq = (SELECT seq FROM tasks WHERE tasks.id = task_notices.task_id)
  WHERE told_state IS NOT NULL
    AND told_state = (SELECT state FROM tasks WHERE tasks.id = task_notices.task_id);
", "
ALTER TABLE tasks ADD COLUMN reopened_ms INTEGER;
ALTER TABLE tasks ADD COLUMN reopen_count INTEGER NOT NULL DEFAULT 0;
", "
CREATE TABLE task_runtime_restrictions(agent_id TEXT PRIMARY KEY);
", "
CREATE TABLE task_restricted_sessions(agent_id TEXT NOT NULL, asid TEXT NOT NULL,
  cleared_ms INTEGER, PRIMARY KEY(agent_id, asid));
", "
ALTER TABLE task_restricted_sessions ADD COLUMN title TEXT;
ALTER TABLE task_restricted_sessions ADD COLUMN cwd TEXT;
ALTER TABLE task_restricted_sessions ADD COLUMN since_ms INTEGER;
ALTER TABLE task_restricted_sessions ADD COLUMN reason TEXT;
", "
ALTER TABLE task_notices ADD COLUMN barrier_group TEXT;
CREATE INDEX task_notices_by_barrier ON task_notices(barrier_group) WHERE barrier_group IS NOT NULL;
"],
};

const DEFAULT_LIST_LIMIT: usize = 100;
const TASK_COLUMNS: &str = "id, kind, goal, cwd, binding, state, summary, exit_code, created_by, created_ms, updated_ms, seq, parent_task_id, origin, label, requester_name, session_title, mentions, client_ref, requester_server_id, reopened_ms, reopen_count";

pub(crate) struct SqliteTaskStore {
    db: Arc<SqliteStore>,
}

impl SqliteTaskStore {
    pub(crate) fn new(db: Arc<SqliteStore>) -> Self {
        Self { db }
    }
}

impl TaskStore for SqliteTaskStore {
    fn insert<'a>(&'a self, task: &'a Task) -> TaskFuture<'a, Task> {
        let task = task.clone();
        Box::pin(self.db.call(move |c| {
            let tx = c.transaction()?;
            let seq = next_seq(&tx)?;
            let mut task = task;
            task.seq = seq;
            tx.execute(
                &format!("INSERT INTO tasks({TASK_COLUMNS}) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22)"),
                params![
                    task.id.0,
                    enum_text(&task.kind)?,
                    task.goal,
                    task.cwd,
                    json_text(&task.binding)?,
                    enum_text(&task.state)?,
                    task.summary,
                    task.exit_code,
                    json_text(&task.created_by)?,
                    task.created_ms as i64,
                    task.updated_ms as i64,
                    task.seq as i64,
                    task.parent.as_ref().map(|p| &p.0),
                    enum_text(&task.origin)?,
                    task.label,
                    task.requester_name,
                    task.session_title,
                    mentions_text(&task.mentions)?,
                    task.client_ref,
                    task.requester_server_id,
                    task.reopened_ms.map(|at| at as i64),
                    task.reopen_count as i64,
                ],
            )?;
            append_event(&tx, &task.id, seq, None, task.state, "created", None)?;
            tx.commit()?;
            Ok(task)
        }))
    }

    fn get<'a>(&'a self, id: &'a TaskId) -> TaskFuture<'a, Option<Task>> {
        let id = id.clone();
        Box::pin(self.db.call(move |c| load(c, &id)))
    }

    fn latest_device_cwd<'a>(
        &'a self,
        device: &'a TaskPrincipal,
    ) -> TaskFuture<'a, Option<String>> {
        let owner = json_text(device);
        Box::pin(async move {
            let owner = owner?;
            self.db
                .call(move |c| {
                    Ok(c.query_row(
                        "SELECT cwd FROM tasks WHERE created_by = ?1 AND origin = 'device' \
                         AND cwd IS NOT NULL ORDER BY created_ms DESC, rowid DESC LIMIT 1",
                        [owner],
                        |row| row.get(0),
                    )
                    .optional()?
                    .flatten())
                })
                .await
        })
    }

    fn list<'a>(&'a self, filter: TaskFilter) -> TaskFuture<'a, Vec<Task>> {
        Box::pin(self.db.call(move |c| {
            let mut sql = format!("SELECT {TASK_COLUMNS} FROM tasks WHERE 1=1");
            let mut args: Vec<String> = Vec::new();
            if let Some(owner) = &filter.created_by {
                args.push(json_text(owner)?);
                sql.push_str(&format!(" AND created_by = ?{}", args.len()));
            }
            if let Some(states) = &filter.states {
                let mut marks = Vec::new();
                for state in states {
                    args.push(enum_text(state)?);
                    marks.push(format!("?{}", args.len()));
                }
                // An empty list matches nothing, as `IN ()` would.
                let marks = if marks.is_empty() {
                    "NULL".to_string()
                } else {
                    marks.join(", ")
                };
                sql.push_str(&format!(" AND state IN ({marks})"));
            }
            if let Some(root) = &filter.root {
                args.push(root.0.clone());
                sql.push_str(&format!(
                    " AND id IN (WITH RECURSIVE tree(id) AS (SELECT id FROM tasks WHERE id = ?{n} \
                     UNION SELECT t.id FROM tasks t JOIN tree ON t.parent_task_id = tree.id) \
                     SELECT id FROM tree)",
                    n = args.len()
                ));
            }
            if let Some(agent_id) = &filter.agent_id {
                args.push(agent_id.clone());
                sql.push_str(&format!(
                    " AND json_extract(binding, '$.kind') = 'agent_session' \
                     AND json_extract(binding, '$.agent_id') = ?{}",
                    args.len()
                ));
            }
            if let Some(asid) = &filter.asid {
                args.push(asid.clone());
                sql.push_str(&format!(
                    " AND json_extract(binding, '$.asid') = ?{} \
                     AND json_extract(binding, '$.kind') = 'agent_session'",
                    args.len()
                ));
            }
            if let Some(asid) = &filter.agent_session {
                args.push(asid.clone());
                sql.push_str(&format!(
                    " AND json_extract(binding, '$.kind') = 'pane' \
                     AND json_extract(binding, '$.agent_session_id') = ?{}",
                    args.len()
                ));
            }
            if let Some(peer_id) = &filter.peer {
                args.push(peer_id.clone());
                sql.push_str(&format!(
                    " AND json_extract(binding, '$.kind') = 'peer' \
                     AND json_extract(binding, '$.peer_id') = ?{}",
                    args.len()
                ));
            }
            if let Some((session_id, pane_id)) = &filter.pane {
                args.push(session_id.clone());
                args.push(pane_id.clone());
                sql.push_str(&format!(
                    " AND json_extract(binding, '$.kind') = 'pane' \
                     AND json_extract(binding, '$.session_id') = ?{} \
                     AND json_extract(binding, '$.pane_id') = ?{}",
                    args.len() - 1,
                    args.len()
                ));
            }
            let limit = if filter.limit == 0 {
                DEFAULT_LIST_LIMIT
            } else {
                filter.limit.min(1000)
            };
            sql.push_str(&format!(
                " ORDER BY updated_ms DESC, seq DESC LIMIT {limit}"
            ));
            let mut stmt = c.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(args.iter()), read_row)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row??);
            }
            Ok(out)
        }))
    }

    fn transition<'a>(&'a self, id: &'a TaskId, change: TaskChange) -> TaskFuture<'a, Task> {
        let id = id.clone();
        Box::pin(self.db.call(move |c| {
            let tx = c.transaction()?;
            let mut task = load(&tx, &id)?.ok_or(TaskStoreError::NotFound)?;
            let reopens = change.reopen
                && change.to == TaskState::Working
                && (matches!(task.state, TaskState::Done | TaskState::Failed)
                    || (matches!(task.binding, TaskBinding::Peer { .. })
                        && !task.state.is_terminal()
                        && change.reopen_count.is_some_and(|count| count > task.reopen_count)))
                && task.kind == super::domain::TaskKind::Delegation
                && !matches!(task.binding, TaskBinding::None);
            // Only the newest assignment owns a live binding. Check inside
            // the transition transaction so reconciliation cannot revive an
            // older row if another assignment appeared after its snapshot.
            let superseded = reopens && tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM tasks WHERE binding = ?1 AND \
                 (created_ms > ?2 OR (created_ms = ?2 AND rowid > \
                 (SELECT rowid FROM tasks WHERE id = ?3))))",
                params![serde_json::to_string(&task.binding)?, task.created_ms as i64, task.id.0],
                |row| row.get::<_, bool>(0),
            )?;
            if superseded || change.expected_seq.is_some_and(|seq| seq != task.seq)
                || (change.reopen && !reopens)
                || (!reopens && !task.state.can_move_to(change.to))
            {
                return Err(TaskStoreError::IllegalTransition {
                    from: task.state,
                    to: change.to,
                }
                .into());
            }
            let from = task.state;
            let seq = next_seq(&tx)?;
            task.state = change.to;
            if let Some(summary) = change.summary {
                task.summary = Some(summary);
            }
            if let Some(code) = change.exit_code {
                task.exit_code = Some(code);
            }
            if let Some(binding) = change.binding {
                task.binding = binding;
            }
            if let Some(title) = change.session_title {
                task.session_title = Some(title);
            }
            task.updated_ms = now_ms();
            task.seq = seq;
            if reopens {
                task.reopened_ms = Some(change.reopened_ms.unwrap_or(task.updated_ms));
                task.reopen_count = change.reopen_count.unwrap_or(task.reopen_count + 1);
                task.exit_code = None;
            }
            tx.execute(
                "UPDATE tasks SET state=?2, summary=?3, exit_code=?4, binding=?5, updated_ms=?6, seq=?7, session_title=?8, reopened_ms=?9, reopen_count=?10 WHERE id=?1",
                params![
                    task.id.0,
                    enum_text(&task.state)?,
                    task.summary,
                    task.exit_code,
                    json_text(&task.binding)?,
                    task.updated_ms as i64,
                    task.seq as i64,
                    task.session_title,
                    task.reopened_ms.map(|at| at as i64),
                    task.reopen_count as i64,
                ],
            )?;
            append_event(
                &tx,
                &task.id,
                seq,
                Some(from),
                change.to,
                &change.source,
                change.note.as_deref(),
            )?;
            tx.commit()?;
            Ok(task)
        }))
    }

    fn child_counts<'a>(
        &'a self,
        ids: Vec<TaskId>,
    ) -> TaskFuture<'a, HashMap<TaskId, ChildCounts>> {
        Box::pin(self.db.call(move |c| {
            let mut out: HashMap<TaskId, ChildCounts> = HashMap::new();
            if ids.is_empty() {
                return Ok(out);
            }
            let marks: Vec<String> = (1..=ids.len()).map(|i| format!("?{i}")).collect();
            let mut stmt = c.prepare(&format!(
                "SELECT parent_task_id, state, COUNT(*) FROM tasks WHERE parent_task_id IN ({}) GROUP BY parent_task_id, state",
                marks.join(", ")
            ))?;
            let rows = stmt.query_map(params_from_iter(ids.iter().map(|id| &id.0)), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?;
            for row in rows {
                let (parent, state, count) = row?;
                out.entry(TaskId(parent))
                    .or_default()
                    .add(parse_enum(&state)?, count as u32);
            }
            Ok(out)
        }))
    }

    fn purge_ended<'a>(&'a self, before_ms: u64) -> TaskFuture<'a, usize> {
        Box::pin(self.db.call(move |c| {
            let tx = c.transaction()?;
            let purged = delete_tasks(
                &tx,
                "state IN ('done', 'failed', 'cancelled') AND updated_ms < ?1 AND NOT EXISTS \
                 (SELECT 1 FROM tasks AS child WHERE child.parent_task_id = tasks.id \
                 AND child.state NOT IN ('done', 'failed', 'cancelled'))",
                [before_ms as i64],
            )?;
            tx.commit()?;
            Ok(purged)
        }))
    }

    fn delete_ended<'a>(&'a self, id: &'a TaskId) -> TaskFuture<'a, (Task, u64)> {
        let id = id.clone();
        Box::pin(self.db.call(move |c| {
            let tx = c.transaction()?;
            let task = load(&tx, &id)?.ok_or(TaskStoreError::NotFound)?;
            if !task.state.ended() {
                return Err(TaskStoreError::Open(task.state).into());
            }
            let open_child = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM tasks WHERE parent_task_id = ?1 \
                 AND state NOT IN ('done', 'failed', 'cancelled'))",
                [&id.0],
                |r| r.get::<_, bool>(0),
            )?;
            if open_child {
                return Err(TaskStoreError::ChildrenOpen.into());
            }
            delete_tasks(&tx, "id = ?1", [&id.0])?;
            let seq = next_seq(&tx)?;
            tx.commit()?;
            Ok((task, seq))
        }))
    }

    fn set_notice<'a>(&'a self, id: &'a TaskId, target: &'a NoticeTarget) -> TaskFuture<'a, ()> {
        self.set_notice_with_barrier(id, target, None)
    }

    fn set_notice_with_barrier<'a>(
        &'a self,
        id: &'a TaskId,
        target: &'a NoticeTarget,
        barrier_group: Option<&'a str>,
    ) -> TaskFuture<'a, ()> {
        let (id, target, barrier_group) = (
            id.0.clone(),
            json_text(target),
            barrier_group.map(str::to_owned),
        );
        Box::pin(async move {
            let target = target?;
            self.db
                .call(move |c| {
                    c.execute(
                        "INSERT INTO task_notices(task_id, target, barrier_group) VALUES(?1, ?2, ?3) \
                         ON CONFLICT(task_id) DO UPDATE SET target=excluded.target, barrier_group=excluded.barrier_group",
                        params![id, target, barrier_group],
                    )?;
                    Ok(())
                })
                .await
        })
    }

    fn notice_of<'a>(&'a self, id: &'a TaskId) -> TaskFuture<'a, Option<NoticeTarget>> {
        let id = id.0.clone();
        Box::pin(self.db.call(move |c| {
            let target: Option<String> = c
                .query_row(
                    "SELECT target FROM task_notices WHERE task_id = ?1",
                    [id],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(target.and_then(|target| serde_json::from_str(&target).ok()))
        }))
    }

    fn pending_notices<'a>(
        &'a self,
        since_ms: u64,
        limit: usize,
    ) -> TaskFuture<'a, Vec<(Task, NoticeTarget)>> {
        Box::pin(async move {
            Ok(self
                .pending_notices_with_barrier(since_ms, limit)
                .await?
                .into_iter()
                .map(|item| (item.task, item.target))
                .collect())
        })
    }

    fn pending_notices_with_barrier<'a>(
        &'a self,
        since_ms: u64,
        limit: usize,
    ) -> TaskFuture<'a, Vec<PendingNotice>> {
        Box::pin(self.db.call(move |c| {
            let reported = REPORTED_STATES
                .iter()
                .map(|state| enum_text(state).map(|text| format!("'{text}'")))
                .collect::<anyhow::Result<Vec<_>>>()?
                .join(", ");
            let mut stmt = c.prepare(&format!(
                "SELECT {TASK_COLUMNS}, target, barrier_group FROM tasks JOIN task_notices ON task_id = id \
                 WHERE state IN ({reported}) AND updated_ms >= ?1 \
                 AND (told_seq IS NULL OR told_seq != seq) \
                 ORDER BY updated_ms DESC LIMIT ?2"
            ))?;
            let rows = stmt.query_map(params![since_ms as i64, limit as i64], |r| {
                Ok((
                    read_row(r)?,
                    r.get::<_, String>(22)?,
                    r.get::<_, Option<String>>(23)?,
                ))
            })?;
            let mut pending = Vec::new();
            for row in rows {
                let (task, target, barrier_group) = row?;
                pending.push(PendingNotice {
                    task: task?,
                    target: serde_json::from_str(&target)?,
                    barrier_group,
                });
            }
            Ok(pending)
        }))
    }

    fn barrier_group_tasks<'a>(
        &'a self,
        target: &'a NoticeTarget,
        barrier_group: &'a str,
        since_ms: u64,
    ) -> TaskFuture<'a, Vec<Task>> {
        let target = json_text(target);
        let group = barrier_group.to_owned();
        Box::pin(async move {
            let target = target?;
            self.db
                .call(move |c| {
                    let mut stmt = c.prepare(&format!(
                        "SELECT {TASK_COLUMNS} FROM tasks JOIN task_notices ON task_id = id \
                         WHERE target = ?1 AND barrier_group = ?2 AND updated_ms >= ?3 \
                         ORDER BY created_ms ASC, seq ASC"
                    ))?;
                    let rows = stmt.query_map(params![target, group, since_ms as i64], read_row)?;
                    let mut tasks = Vec::new();
                    for row in rows {
                        tasks.push(row??);
                    }
                    Ok(tasks)
                })
                .await
        })
    }

    fn mark_told<'a>(&'a self, task: &'a Task, at_ms: u64) -> TaskFuture<'a, ()> {
        let (id, state, seq) = (task.id.0.clone(), task.state, task.seq);
        Box::pin(self.db.call(move |c| {
            c.execute(
                "UPDATE task_notices SET told_state = ?2, told_seq = ?3, delivered_to_parent_ms = ?4 WHERE task_id = ?1",
                params![id, enum_text(&state)?, seq as i64, at_ms as i64],
            )?;
            Ok(())
        }))
    }

    fn events<'a>(&'a self, id: &'a TaskId) -> TaskFuture<'a, Vec<TaskEvent>> {
        let id = id.clone();
        Box::pin(self.db.call(move |c| {
            let mut stmt = c.prepare(
                "SELECT seq, at_ms, from_state, to_state, source, note FROM task_events WHERE task_id=?1 ORDER BY seq",
            )?;
            let rows = stmt.query_map([&id.0], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<String>>(5)?,
                ))
            })?;
            let mut out = Vec::new();
            for row in rows {
                let (seq, at_ms, from, to, source, note) = row?;
                out.push(TaskEvent {
                    task_id: id.clone(),
                    seq: seq as u64,
                    at_ms: at_ms as u64,
                    from: from.as_deref().map(parse_enum).transpose()?,
                    to: parse_enum(&to)?,
                    source,
                    note,
                });
            }
            Ok(out)
        }))
    }
}

fn next_seq(tx: &Transaction<'_>) -> anyhow::Result<u64> {
    let value: i64 = tx.query_row(
        "UPDATE tasks_seq SET value = value + 1 RETURNING value",
        [],
        |r| r.get(0),
    )?;
    Ok(value as u64)
}

fn append_event(
    tx: &Transaction<'_>,
    id: &TaskId,
    seq: u64,
    from: Option<TaskState>,
    to: TaskState,
    source: &str,
    note: Option<&str>,
) -> anyhow::Result<()> {
    let from = from.map(|s| enum_text(&s)).transpose()?;
    tx.execute(
        "INSERT INTO task_events(task_id, seq, at_ms, from_state, to_state, source, note) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![id.0, seq as i64, now_ms() as i64, from, enum_text(&to)?, source, note],
    )?;
    Ok(())
}

fn load(c: &Connection, id: &TaskId) -> anyhow::Result<Option<Task>> {
    c.query_row(
        &format!("SELECT {TASK_COLUMNS} FROM tasks WHERE id=?1"),
        [&id.0],
        read_row,
    )
    .optional()?
    .transpose()
}

/// Why an agent may not hold an owner-level runtime credential (PR #67).
///
/// Intent: a provider session that ran work from another computer (or from an
/// assistant whose lineage cannot be resolved) can be resumed later. A shared
/// runtime credential would hand that conversation owner authority, so it is
/// refused while such a session may still exist. The evidence is the session,
/// not the task: retention forgetting a finished task keeps the session id
/// (`task_restricted_sessions`), and only the session's deletion -- seen
/// through the gateway, or confirmed by the provider -- clears it. An agent
/// row in `task_runtime_restrictions` was written by an earlier gateway that
/// kept no session ids; it stays until the owner forgets it explicitly
/// ([`forget_unrecorded_restriction`]), because no deletion can be matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuntimeBlock {
    pub agent_id: String,
    /// Restricted provider sessions that are not known to be deleted.
    pub sessions: Vec<String>,
    /// What is known about each of `sessions`, in the same order.
    pub details: Vec<RestrictedSession>,
    /// An earlier gateway recorded a restriction without session ids.
    pub unrecorded: bool,
}

/// Why a provider session is restricted, as far as the gateway recorded it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RestrictedSession {
    pub asid: String,
    pub title: Option<String>,
    pub cwd: Option<String>,
    /// When the delegating task was created.
    pub since_ms: Option<u64>,
    pub reason: Option<Restriction>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Restriction {
    Remote,
    Unattributed,
}

impl Restriction {
    fn code(self) -> &'static str {
        match self {
            Self::Remote => "remote",
            Self::Unattributed => "unattributed",
        }
    }

    fn from_code(code: &str) -> Option<Self> {
        match code {
            "remote" => Some(Self::Remote),
            "unattributed" => Some(Self::Unattributed),
            _ => None,
        }
    }

    fn describe(self) -> &'static str {
        match self {
            Self::Remote => "ran work from another computer",
            Self::Unattributed => "ran work from an unattributed assistant",
        }
    }
}

impl RuntimeBlock {
    /// One line per retained session, id first, for the owner who has to
    /// delete them: `<id>  <title>  <directory>  <since>  <why>`, `-` where
    /// the gateway never recorded a field.
    pub(crate) fn session_lines(&self) -> Vec<String> {
        self.details
            .iter()
            .map(|d| {
                let since = d.since_ms.map_or_else(
                    || "-".to_owned(),
                    |ms| {
                        let iso = crate::agents::adapters::t3::client::iso_from_ms(ms);
                        format!("{}Z", &iso[..16])
                    },
                );
                let clean = |v: &Option<String>| match v.as_deref().map(str::trim) {
                    Some(v) if !v.is_empty() => v.replace(['\n', '\t'], " "),
                    _ => "-".to_owned(),
                };
                format!(
                    "{}  {}  {}  {}  {}",
                    d.asid,
                    clean(&d.title),
                    clean(&d.cwd),
                    since,
                    d.reason.map_or("-", Restriction::describe)
                )
            })
            .collect()
    }

    /// How to delete the sessions listed by [`Self::session_lines`].
    pub(crate) fn delete_hint(&self) -> String {
        if self.agent_id == "opencode" {
            "Delete them in the App, or run `opencode session delete <id>` for each id above."
                .into()
        } else {
            "Delete them in the App, or with the agent's own CLI.".into()
        }
    }

    /// What the App and `muqun-gateway agent` show: no session ids, since
    /// discovery also reaches linked computers.
    pub(crate) fn summary(&self) -> String {
        let mut parts = Vec::new();
        if !self.sessions.is_empty() {
            parts.push(format!(
                "{} retained session(s) ran work from another computer or an unattributed assistant; delete them to restore the tools",
                self.sessions.len()
            ));
        }
        if self.unrecorded {
            parts.push(format!(
                "an earlier gateway recorded such a session without its id; once those sessions are gone, run `muqun-gateway mcp forget-delegated {}`",
                self.agent_id
            ));
        }
        parts.join("; ")
    }
}

impl std::fmt::Display for RuntimeBlock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "runtime_scope_conflict: retained delegated sessions require isolated credentials: {}",
            self.summary()
        )?;
        if !self.sessions.is_empty() {
            write!(f, " (sessions: {})", self.sessions.join(", "))?;
        }
        Ok(())
    }
}

impl std::error::Error for RuntimeBlock {}

#[cfg(test)]
pub(crate) fn runtime_registration_allowed(c: &Connection, agent_id: &str) -> anyhow::Result<bool> {
    Ok(runtime_block(c, agent_id)?.is_none())
}

/// What withholds an owner runtime credential from `agent_id`, if anything.
/// Retained provider sessions can resume after their tasks finish, so all
/// task states participate. A bounded ancestry walk fails closed on
/// missing/cyclic records. Task origin policy is shared with the execution
/// service.
pub(crate) fn runtime_block(
    c: &Connection,
    agent_id: &str,
) -> anyhow::Result<Option<RuntimeBlock>> {
    let unrecorded = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM task_runtime_restrictions WHERE agent_id = ?1)",
        [agent_id],
        |row| row.get::<_, bool>(0),
    )?;
    let mut cleared = std::collections::HashSet::new();
    let mut found = std::collections::BTreeMap::new();
    {
        let mut query = c.prepare(
            "SELECT asid, cleared_ms IS NOT NULL, title, cwd, since_ms, reason \
             FROM task_restricted_sessions WHERE agent_id = ?1",
        )?;
        for row in query.query_map([agent_id], |r| {
            Ok((
                RestrictedSession {
                    asid: r.get(0)?,
                    title: r.get(2)?,
                    cwd: r.get(3)?,
                    since_ms: r.get::<_, Option<i64>>(4)?.map(|v| v as u64),
                    reason: r
                        .get::<_, Option<String>>(5)?
                        .as_deref()
                        .and_then(Restriction::from_code),
                },
                r.get::<_, bool>(1)?,
            ))
        })? {
            let (session, gone) = row?;
            if gone {
                cleared.insert(session.asid);
            } else {
                found.insert(session.asid.clone(), session);
            }
        }
    }
    for session in restricted_ledger_sessions(c, agent_id)? {
        if !cleared.contains(&session.asid) {
            // The live task knows more than a row an older gateway wrote.
            found.insert(session.asid.clone(), session);
        }
    }
    // A session started with its task's own credential is never given the
    // shared one (the ACP driver asks `session_isolated` on every start), so
    // it does not withhold that credential from the agent's other sessions.
    let mut details = Vec::new();
    for session in found.into_values() {
        if !crate::mcp::session_tokens::scoped_session(c, agent_id, &session.asid)? {
            details.push(session);
        }
    }
    Ok((unrecorded || !details.is_empty()).then(|| RuntimeBlock {
        agent_id: agent_id.to_owned(),
        sessions: details.iter().map(|d| d.asid.clone()).collect(),
        details,
        unrecorded,
    }))
}

/// Provider sessions of `agent_id` whose ledger task does not resolve to a
/// local owner root, with what the task says about them.
fn restricted_ledger_sessions(
    c: &Connection,
    agent_id: &str,
) -> anyhow::Result<Vec<RestrictedSession>> {
    let mut query = c.prepare(&format!("SELECT {TASK_COLUMNS} FROM tasks WHERE json_extract(binding, '$.kind') = 'agent_session' AND json_extract(binding, '$.agent_id') = ?1"))?;
    let rows = query.query_map([agent_id], read_row)?;
    let mut out: Vec<RestrictedSession> = Vec::new();
    for row in rows {
        let task = row??;
        let TaskBinding::AgentSession { asid, .. } = &task.binding else {
            continue;
        };
        let (asid, title, cwd, since_ms) = (
            asid.clone(),
            task.session_title.clone().or_else(|| task.label.clone()),
            task.cwd.clone(),
            task.created_ms,
        );
        let Some(reason) = restriction(c, task)? else {
            continue;
        };
        let session = RestrictedSession {
            asid,
            title,
            cwd,
            since_ms: Some(since_ms),
            reason: Some(reason),
        };
        // Several tasks can share a session; the earliest says since when.
        match out.iter_mut().find(|s| s.asid == session.asid) {
            Some(known) if known.since_ms <= session.since_ms => {}
            Some(known) => *known = session,
            None => out.push(session),
        }
    }
    Ok(out)
}

/// `None` when the task resolves to a local owner root.
fn restriction(c: &Connection, mut task: Task) -> anyhow::Result<Option<Restriction>> {
    let mut visited = std::collections::HashSet::new();
    for depth in 0..64 {
        if depth == 63 || !visited.insert(task.id.clone()) {
            return Ok(Some(Restriction::Unattributed));
        }
        match task.forwarding_ancestry() {
            super::domain::ForwardingAncestry::Local => return Ok(None),
            super::domain::ForwardingAncestry::Remote => return Ok(Some(Restriction::Remote)),
            super::domain::ForwardingAncestry::Unknown => {
                return Ok(Some(Restriction::Unattributed))
            }
            super::domain::ForwardingAncestry::Parent(parent) => {
                let Some(parent) = load(c, parent)? else {
                    return Ok(Some(Restriction::Unattributed));
                };
                task = parent;
            }
        }
    }
    Ok(Some(Restriction::Unattributed))
}

/// Delete the tasks `which` (a condition on `tasks`, with `params`) selects,
/// with every row kept for them: their events, notices and the tombstones of
/// deleted sessions only they still named. Retention and the device's delete
/// both go through here. How many tasks went.
fn delete_tasks(
    tx: &Transaction<'_>,
    which: &str,
    params: impl rusqlite::Params + Copy,
) -> anyhow::Result<usize> {
    // A finished ledger task is not proof that its provider session
    // (or provider-native children) has been deleted. Keep the
    // restricted session ids when the tasks are forgotten.
    retain_runtime_restrictions(tx)?;
    tx.execute(
        &format!("DELETE FROM task_events WHERE task_id IN (SELECT id FROM tasks WHERE {which})"),
        params,
    )?;
    let deleted = tx.execute(&format!("DELETE FROM tasks WHERE {which}"), params)?;
    tx.execute(
        "DELETE FROM task_notices WHERE task_id NOT IN (SELECT id FROM tasks)",
        [],
    )?;
    // A deleted session's tombstone is needed only while a ledger
    // task still names it.
    tx.execute(
        "DELETE FROM task_restricted_sessions WHERE cleared_ms IS NOT NULL AND NOT EXISTS \
         (SELECT 1 FROM tasks WHERE json_extract(tasks.binding, '$.kind') = 'agent_session' \
         AND json_extract(tasks.binding, '$.agent_id') = task_restricted_sessions.agent_id \
         AND json_extract(tasks.binding, '$.asid') = task_restricted_sessions.asid)",
        [],
    )?;
    Ok(deleted)
}

fn retain_runtime_restrictions(c: &Connection) -> anyhow::Result<()> {
    let agents = {
        let mut query = c.prepare("SELECT DISTINCT json_extract(binding, '$.agent_id') FROM tasks WHERE json_extract(binding, '$.kind') = 'agent_session'")?;
        let agents = query
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        agents
    };
    for agent in agents {
        for s in restricted_ledger_sessions(c, &agent)? {
            c.execute(
                "INSERT INTO task_restricted_sessions(agent_id, asid, title, cwd, since_ms, reason) \
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6) \
                 ON CONFLICT(agent_id, asid) DO UPDATE SET \
                   title = COALESCE(title, excluded.title), cwd = COALESCE(cwd, excluded.cwd), \
                   since_ms = COALESCE(since_ms, excluded.since_ms), \
                   reason = COALESCE(reason, excluded.reason)",
                params![
                    agent,
                    s.asid,
                    s.title,
                    s.cwd,
                    s.since_ms.map(|v| v as i64),
                    s.reason.map(Restriction::code)
                ],
            )?;
        }
    }
    Ok(())
}

/// The provider session `asid` of `agent_id` is gone: it no longer withholds
/// the runtime credential. A tombstone is written only for a session that
/// was restricted; it is kept while a ledger task still names the session.
pub(crate) fn clear_restricted_session(
    c: &Connection,
    agent_id: &str,
    asid: &str,
) -> anyhow::Result<bool> {
    let restricted = restricted_ledger_sessions(c, agent_id)?
        .iter()
        .any(|s| s.asid == asid);
    let changed = c.execute(
        "INSERT INTO task_restricted_sessions(agent_id, asid, cleared_ms) \
         SELECT ?1, ?2, ?3 WHERE ?4 OR EXISTS(SELECT 1 FROM task_restricted_sessions \
           WHERE agent_id = ?1 AND asid = ?2 AND cleared_ms IS NULL) \
         ON CONFLICT(agent_id, asid) DO UPDATE SET cleared_ms = excluded.cleared_ms \
           WHERE task_restricted_sessions.cleared_ms IS NULL",
        params![agent_id, asid, now_ms() as i64, restricted],
    )?;
    Ok(changed > 0)
}

/// The owner's explicit decision that an earlier gateway's restriction for
/// `agent_id`, which named no session, no longer applies. Restricted sessions
/// that are known by id still clear only when they are deleted.
pub(crate) fn forget_unrecorded_restriction(
    c: &Connection,
    agent_id: &str,
) -> anyhow::Result<bool> {
    Ok(c.execute(
        "DELETE FROM task_runtime_restrictions WHERE agent_id = ?1",
        [agent_id],
    )? > 0)
}

fn read_row(r: &Row<'_>) -> rusqlite::Result<anyhow::Result<Task>> {
    let id: String = r.get(0)?;
    let kind: String = r.get(1)?;
    let goal: String = r.get(2)?;
    let cwd: Option<String> = r.get(3)?;
    let binding: String = r.get(4)?;
    let state: String = r.get(5)?;
    let summary: Option<String> = r.get(6)?;
    let exit_code: Option<i32> = r.get(7)?;
    let created_by: String = r.get(8)?;
    let created_ms: i64 = r.get(9)?;
    let updated_ms: i64 = r.get(10)?;
    let seq: i64 = r.get(11)?;
    let parent: Option<String> = r.get(12)?;
    let origin: String = r.get(13)?;
    let label: Option<String> = r.get(14)?;
    let requester_name: Option<String> = r.get(15)?;
    let session_title: Option<String> = r.get(16)?;
    let mentions: Option<String> = r.get(17)?;
    let client_ref: Option<String> = r.get(18)?;
    let requester_server_id: Option<String> = r.get(19)?;
    // Only this gateway writes the column; a value it cannot read costs the
    // task its mentions, never the whole row.
    let mentions: Vec<String> = mentions
        .map(|text| {
            serde_json::from_str(&text).unwrap_or_else(|error| {
                tracing::warn!(task = %id, "unreadable mentions, read as none: {error}");
                Vec::new()
            })
        })
        .unwrap_or_default();
    Ok((|| {
        Ok(Task {
            id: TaskId(id),
            kind: parse_enum(&kind)?,
            goal,
            cwd,
            binding: serde_json::from_str::<TaskBinding>(&binding)?,
            state: parse_enum(&state)?,
            summary,
            exit_code,
            created_by: serde_json::from_str(&created_by)?,
            created_ms: created_ms as u64,
            updated_ms: updated_ms as u64,
            seq: seq as u64,
            parent: parent.map(TaskId),
            origin: parse_enum(&origin)?,
            label,
            requester_name,
            session_title,
            mentions,
            client_ref,
            requester_server_id,
            reopened_ms: r.get::<_, Option<i64>>(20)?.map(|at| at as u64),
            reopen_count: r.get::<_, i64>(21)? as u64,
        })
    })())
}

/// `NULL` for none, as rows written before mentions existed.
fn mentions_text(mentions: &[String]) -> anyhow::Result<Option<String>> {
    Ok(match mentions {
        [] => None,
        names => Some(json_text(&names)?),
    })
}

fn json_text<T: Serialize>(value: &T) -> anyhow::Result<String> {
    Ok(serde_json::to_string(value)?)
}

/// A unit enum as its bare snake_case name.
fn enum_text<T: Serialize>(value: &T) -> anyhow::Result<String> {
    match serde_json::to_value(value)? {
        serde_json::Value::String(s) => Ok(s),
        other => anyhow::bail!("not a plain enum: {other}"),
    }
}

fn parse_enum<T: DeserializeOwned>(text: &str) -> anyhow::Result<T> {
    Ok(serde_json::from_value(serde_json::Value::String(
        text.to_string(),
    ))?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::domain::*;
    use crate::tasks::ports::TaskStore;

    fn temp_store(name: &str) -> Arc<SqliteStore> {
        SqliteStore::open(
            &crate::test_state_dir().join(format!("{name}-{}.sqlite3", uuid::Uuid::new_v4())),
            None,
            &[MIGRATION, crate::mcp::session_tokens::MIGRATION],
        )
        .unwrap()
    }

    fn task(created_by: &str) -> Task {
        Task {
            id: TaskId::new(),
            kind: TaskKind::Delegation,
            goal: "reply PONG".into(),
            cwd: Some("/tmp/p".into()),
            binding: TaskBinding::None,
            state: TaskState::Queued,
            summary: None,
            exit_code: None,
            created_by: TaskPrincipal {
                kind: PrincipalKind::Assistant,
                id: created_by.into(),
            },
            created_ms: 1,
            updated_ms: 1,
            seq: 0,
            parent: None,
            origin: TaskOrigin::Mcp,
            label: None,
            requester_name: None,
            session_title: None,
            mentions: Vec::new(),
            client_ref: None,
            requester_server_id: None,
            reopened_ms: None,
            reopen_count: 0,
        }
    }

    fn change(to: TaskState) -> TaskChange {
        TaskChange {
            to,
            source: "test".into(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn only_the_latest_assignment_on_a_binding_can_reopen() {
        let store = SqliteTaskStore::new(temp_store("reopen-binding"));
        let mut first = task("owner");
        first.state = TaskState::Done;
        first.binding = TaskBinding::AgentSession {
            agent_id: "opencode".into(),
            asid: "reused-session".into(),
        };
        let first = store.insert(&first).await.unwrap();
        let mut next = first.clone();
        next.id = TaskId::new();
        let next = store.insert(&next).await.unwrap();
        let reopen = |row: &Task| TaskChange {
            reopen: true,
            expected_seq: Some(row.seq),
            ..change(TaskState::Working)
        };
        assert!(store.transition(&first.id, reopen(&first)).await.is_err());
        assert_eq!(
            store.get(&first.id).await.unwrap().unwrap().state,
            TaskState::Done
        );
        assert_eq!(
            store
                .transition(&next.id, reopen(&next))
                .await
                .unwrap()
                .state,
            TaskState::Working
        );
    }

    #[tokio::test]
    async fn insert_then_transition_round_trips_and_logs_events() {
        let store = SqliteTaskStore::new(temp_store("tasks"));
        let t = store.insert(&task("pane:a/b")).await.unwrap();
        assert!(t.seq > 0);
        let t = store
            .transition(&t.id, change(TaskState::Dispatching))
            .await
            .unwrap();
        let t = store
            .transition(
                &t.id,
                TaskChange {
                    binding: Some(TaskBinding::AgentSession {
                        agent_id: "opencode".into(),
                        asid: "ses_1".into(),
                    }),
                    ..change(TaskState::Working)
                },
            )
            .await
            .unwrap();
        assert_eq!(t.state, TaskState::Working);
        assert!(matches!(t.binding, TaskBinding::AgentSession { .. }));
        let events = store.events(&t.id).await.unwrap();
        assert_eq!(
            events.iter().map(|e| e.to).collect::<Vec<_>>(),
            vec![
                TaskState::Queued,
                TaskState::Dispatching,
                TaskState::Working
            ]
        );
        assert_eq!(events[0].from, None);
        assert_eq!(events[2].from, Some(TaskState::Dispatching));
        assert!(events.windows(2).all(|w| w[0].seq < w[1].seq));
    }

    #[tokio::test]
    async fn runtime_registration_retains_restricted_ancestry_after_task_purge() {
        let db = temp_store("runtime-restrictions");
        let store = SqliteTaskStore::new(db.clone());
        let mut remote = task("peer");
        remote.origin = TaskOrigin::Peer;
        remote.created_by.kind = PrincipalKind::Gateway;
        remote.state = TaskState::Done;
        let remote = store.insert(&remote).await.unwrap();
        let mut child = task("legacy-agent");
        child.parent = Some(remote.id);
        child.binding = TaskBinding::AgentSession {
            agent_id: "codex".into(),
            asid: "retained-provider-child".into(),
        };
        child.state = TaskState::Cancelled;
        child.session_title = Some("Fix the build".into());
        child.cwd = Some("/work/app".into());
        child.created_ms = 1_700_000_000_000;
        store.insert(&child).await.unwrap();
        assert!(!db
            .call(|c| runtime_registration_allowed(c, "codex"))
            .await
            .unwrap());
        assert!(db
            .call(|c| runtime_registration_allowed(c, "opencode"))
            .await
            .unwrap());
        assert_eq!(store.purge_ended(now_ms() + 1).await.unwrap(), 2);
        // The provider session is not deleted by ledger retention. Neither
        // cancellation nor clearing old tasks may silently elevate its grant.
        let block = db
            .call(|c| runtime_block(c, "codex"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(block.sessions, ["retained-provider-child"]);
        assert!(!block.unrecorded);
        // What the owner needs to find and delete it survives the purge.
        assert_eq!(
            block.session_lines(),
            ["retained-provider-child  Fix the build  /work/app  2023-11-14T22:13Z  ran work from another computer"]
        );
        assert!(db
            .call(|c| runtime_registration_allowed(c, "opencode"))
            .await
            .unwrap());
        // Deleting that session is what clears it, and it stays clear.
        let clear =
            |asid: &'static str| db.call(move |c| clear_restricted_session(c, "codex", asid));
        assert!(!clear("unrelated").await.unwrap());
        assert!(clear("retained-provider-child").await.unwrap());
        store.purge_ended(now_ms() + 1).await.unwrap();
        assert!(db
            .call(|c| runtime_registration_allowed(c, "codex"))
            .await
            .unwrap());
    }

    /// A session started for another computer's task with its own
    /// credential never gets the shared one (the driver isolates it), so it
    /// does not withhold that credential from the agent's other sessions --
    /// before or after its task is purged. An isolated-but-unrecorded one
    /// (a shared credential could reach it) still does.
    #[tokio::test]
    async fn a_task_session_with_its_own_credential_does_not_withhold_the_shared_one() {
        let db = temp_store("scoped-sessions");
        let store = SqliteTaskStore::new(db.clone());
        for asid in ["scoped", "unscoped"] {
            let mut remote = task("peer");
            remote.origin = TaskOrigin::Peer;
            remote.created_by.kind = PrincipalKind::Gateway;
            remote.state = TaskState::Done;
            remote.binding = TaskBinding::AgentSession {
                agent_id: "claude".into(),
                asid: asid.into(),
            };
            store.insert(&remote).await.unwrap();
        }
        let blocked = || async {
            db.call(|c| runtime_block(c, "claude"))
                .await
                .unwrap()
                .map(|block| block.sessions)
        };
        assert_eq!(blocked().await.unwrap(), ["scoped", "unscoped"]);
        db.call(|c| {
            c.execute(
                "INSERT INTO task_scoped_sessions(agent_id, asid, task_id, created_ms) \
                 VALUES('claude', 'scoped', 't', 0)",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(blocked().await.unwrap(), ["unscoped"]);
        store.purge_ended(now_ms() + 1).await.unwrap();
        assert_eq!(blocked().await.unwrap(), ["unscoped"]);
        for (asid, isolated) in [("scoped", true), ("unscoped", true), ("chat", false)] {
            assert_eq!(
                db.call(move |c| crate::mcp::session_tokens::session_isolated(c, "claude", asid))
                    .await
                    .unwrap(),
                isolated,
                "{asid}"
            );
        }
    }

    /// The mini's state: an OpenCode session delegated from a peer, and the
    /// agent-wide row a 0.14 gateway wrote on every purge pass.
    #[tokio::test]
    async fn a_delegated_opencode_session_withholds_tools_until_deleted() {
        let db = temp_store("runtime-opencode");
        let store = SqliteTaskStore::new(db.clone());
        let mut delegated = task("peer");
        delegated.origin = TaskOrigin::Peer;
        delegated.created_by.kind = PrincipalKind::Gateway;
        delegated.binding = TaskBinding::AgentSession {
            agent_id: "opencode".into(),
            asid: "ses_delegated".into(),
        };
        let delegated = store.insert(&delegated).await.unwrap();
        let blocked = || db.call(|c| runtime_block(c, "opencode"));
        let sessions = |block: Option<RuntimeBlock>| block.map(|b| (b.sessions, b.unrecorded));
        let held = Some((vec!["ses_delegated".to_owned()], false));
        assert_eq!(sessions(blocked().await.unwrap()), held);
        db.call(|c| {
            c.execute(
                "INSERT INTO task_runtime_restrictions(agent_id) VALUES('opencode')",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
        for state in [TaskState::Dispatching, TaskState::Working, TaskState::Done] {
            store
                .transition(&delegated.id, change(state))
                .await
                .unwrap();
        }
        store.purge_ended(now_ms() + 1).await.unwrap();
        let held = Some((vec!["ses_delegated".to_owned()], true));
        assert_eq!(sessions(blocked().await.unwrap()), held);
        // The App deletes the session; only the unnamed legacy row is left,
        // and the token error says how to clear each part.
        db.call(|c| clear_restricted_session(c, "opencode", "ses_delegated"))
            .await
            .unwrap();
        let block = blocked().await.unwrap().unwrap();
        assert_eq!((block.sessions.len(), block.unrecorded), (0, true));
        assert!(block
            .to_string()
            .contains("muqun-gateway mcp forget-delegated opencode"));
        assert!(db
            .call(|c| forget_unrecorded_restriction(c, "opencode"))
            .await
            .unwrap());
        assert_eq!(blocked().await.unwrap(), None);
    }

    #[tokio::test]
    async fn runtime_registration_accepts_owner_roots_and_refuses_broken_ancestry() {
        let db = temp_store("runtime-roots");
        let store = SqliteTaskStore::new(db.clone());
        let mut owned = task("runtime:codex");
        owned.binding = TaskBinding::AgentSession {
            agent_id: "codex".into(),
            asid: "owned".into(),
        };
        store.insert(&owned).await.unwrap();
        assert!(db
            .call(|c| runtime_registration_allowed(c, "codex"))
            .await
            .unwrap());
        let mut orphan = task("runtime:codex");
        orphan.binding = owned.binding;
        orphan.parent = Some(TaskId("missing-parent".into()));
        store.insert(&orphan).await.unwrap();
        assert!(!db
            .call(|c| runtime_registration_allowed(c, "codex"))
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn only_tasks_that_ended_before_the_cutoff_are_purged_with_their_events() {
        let store = SqliteTaskStore::new(temp_store("tasks-purge"));
        let ended = |to| {
            let store = &store;
            async move {
                let t = store.insert(&task("a")).await.unwrap();
                for step in [TaskState::Dispatching, TaskState::Working, to] {
                    store.transition(&t.id, change(step)).await.unwrap();
                }
                t
            }
        };
        let done = ended(TaskState::Done).await;
        let cancelled = ended(TaskState::Cancelled).await;
        let open = store.insert(&task("a")).await.unwrap();
        // An ended parent stays while a child of it is still open.
        let parent = ended(TaskState::Failed).await;
        let child = store
            .insert(&Task {
                parent: Some(parent.id.clone()),
                ..task("a")
            })
            .await
            .unwrap();

        assert_eq!(store.purge_ended(1).await.unwrap(), 0, "nothing that old");
        assert_eq!(store.purge_ended(now_ms() + 1).await.unwrap(), 2);
        for (id, kept) in [
            (&done.id, false),
            (&cancelled.id, false),
            (&open.id, true),
            (&parent.id, true),
            (&child.id, true),
        ] {
            assert_eq!(store.get(id).await.unwrap().is_some(), kept, "{id:?}");
            assert_eq!(!store.events(id).await.unwrap().is_empty(), kept, "{id:?}");
        }
    }

    /// Retention and the device's delete forget a task alike: its events and
    /// notice go, the restriction on the session it ran stays.
    #[tokio::test]
    async fn purge_and_delete_forget_a_task_alike() {
        for delete in [false, true] {
            let db = temp_store("tasks-forget");
            let store = SqliteTaskStore::new(db.clone());
            let mut t = task("peer");
            t.origin = TaskOrigin::Peer;
            t.created_by.kind = PrincipalKind::Gateway;
            t.binding = TaskBinding::AgentSession {
                agent_id: "codex".into(),
                asid: "ses_kept".into(),
            };
            let t = store.insert(&t).await.unwrap();
            for step in [TaskState::Dispatching, TaskState::Working, TaskState::Done] {
                store.transition(&t.id, change(step)).await.unwrap();
            }
            let target = NoticeTarget::Session {
                agent_id: "codex".into(),
                asid: "parent".into(),
            };
            store.set_notice(&t.id, &target).await.unwrap();
            if delete {
                store.delete_ended(&t.id).await.unwrap();
            } else {
                assert_eq!(store.purge_ended(now_ms() + 1).await.unwrap(), 1);
            }
            let id = t.id.0.clone();
            let left = db
                .call(move |c| {
                    Ok(c.query_row(
                        "SELECT (SELECT COUNT(*) FROM tasks WHERE id = ?1) \
                         + (SELECT COUNT(*) FROM task_events WHERE task_id = ?1) \
                         + (SELECT COUNT(*) FROM task_notices WHERE task_id = ?1)",
                        [&id],
                        |r| r.get::<_, i64>(0),
                    )?)
                })
                .await
                .unwrap();
            assert_eq!(left, 0, "delete={delete}");
            let block = db.call(|c| runtime_block(c, "codex")).await.unwrap();
            assert_eq!(block.unwrap().sessions, ["ses_kept"], "delete={delete}");
        }
    }

    #[tokio::test]
    async fn an_illegal_transition_is_refused_and_leaves_the_row() {
        let store = SqliteTaskStore::new(temp_store("illegal"));
        let t = store.insert(&task("pane:a/b")).await.unwrap();
        let err = store
            .transition(&t.id, change(TaskState::Working))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("cannot move"), "{err}");
        assert_eq!(
            store.get(&t.id).await.unwrap().unwrap().state,
            TaskState::Queued
        );
        assert_eq!(store.events(&t.id).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_unknown_task_is_not_found() {
        let store = SqliteTaskStore::new(temp_store("missing"));
        let id = TaskId::new();
        assert!(store.get(&id).await.unwrap().is_none());
        let err = store
            .transition(&id, change(TaskState::Dispatching))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not found"), "{err}");
    }

    /// A notice told before steps were recorded is not told again on upgrade.
    #[tokio::test]
    async fn an_upgrade_re_tells_nothing() {
        let path =
            crate::test_state_dir().join(format!("tasks-v8-{}.sqlite3", uuid::Uuid::new_v4()));
        let v8 = Migration {
            namespace: "tasks",
            steps: &MIGRATION.steps[..8],
        };
        {
            let old = SqliteStore::open(&path, None, &[v8]).unwrap();
            old.call(|c| {
                c.execute(
                    "INSERT INTO tasks(id, kind, goal, cwd, binding, state, summary, exit_code, created_by, created_ms, updated_ms, seq, origin) VALUES('t_told', 'delegation', 'g', NULL, '{\"kind\":\"none\"}', 'done', 'ok', NULL, '{\"kind\":\"assistant\",\"id\":\"a\"}', 1, ?1, 7, 'agent')",
                    [now_ms() as i64],
                )?;
                c.execute(
                    "INSERT INTO task_notices(task_id, target, told_state, delivered_to_parent_ms) VALUES('t_told', '{\"kind\":\"session\",\"agent_id\":\"opencode\",\"asid\":\"s\"}', 'done', 1)",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        }
        let store = SqliteTaskStore::new(SqliteStore::open(&path, None, &[MIGRATION]).unwrap());
        assert!(store.pending_notices(0, 10).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_store_from_before_parents_reads_its_rows_as_mcp_roots() {
        let path =
            crate::test_state_dir().join(format!("tasks-v1-{}.sqlite3", uuid::Uuid::new_v4()));
        let v1 = Migration {
            namespace: "tasks",
            steps: &MIGRATION.steps[..1],
        };
        {
            let old = SqliteStore::open(&path, None, &[v1]).unwrap();
            old.call(|c| {
                c.execute(
                    "INSERT INTO tasks(id, kind, goal, cwd, binding, state, summary, exit_code, created_by, created_ms, updated_ms, seq) VALUES('t_old', 'command', 'make', NULL, '{\"kind\":\"none\"}', 'done', 'ok', 0, '{\"kind\":\"assistant\",\"id\":\"a\"}', 1, 1, 1)",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        }
        let store = SqliteTaskStore::new(SqliteStore::open(&path, None, &[MIGRATION]).unwrap());
        let indexed: bool = store
            .db
            .call(|c| {
                Ok(c.query_row(
                    "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND name = 'tasks_device_cwd'",
                    [],
                    |row| row.get::<_, i64>(0),
                )? == 1)
            })
            .await
            .unwrap();
        assert!(indexed, "the device cwd index is created on upgrade");
        let old = store.get(&TaskId("t_old".into())).await.unwrap().unwrap();
        assert_eq!(old.origin, TaskOrigin::Mcp);
        assert_eq!(old.parent, None);
        assert_eq!((old.label, old.requester_name), (None, None));
        assert_eq!(old.summary.as_deref(), Some("ok"));

        let mut child = task("pane:a/b");
        child.parent = Some(old.id.clone());
        child.origin = TaskOrigin::Agent;
        child.label = Some("tests".into());
        let child = store.insert(&child).await.unwrap();
        let read = store.get(&child.id).await.unwrap().unwrap();
        assert_eq!(read.parent, Some(old.id.clone()));
        assert_eq!(read.origin, TaskOrigin::Agent);
        assert_eq!(read.label.as_deref(), Some("tests"));
        let counts = store.child_counts(vec![old.id.clone()]).await.unwrap();
        assert_eq!(counts[&old.id].total, 1);
    }

    /// root -> a -> a1, root -> b; another tree elsewhere.
    #[tokio::test]
    async fn a_root_lists_its_whole_tree_and_counts_direct_children() {
        let store = SqliteTaskStore::new(temp_store("tree"));
        let under = |parent: Option<&Task>| {
            let mut t = task("pane:a/b");
            t.parent = parent.map(|p| p.id.clone());
            t
        };
        let root = store.insert(&under(None)).await.unwrap();
        let a = store.insert(&under(Some(&root))).await.unwrap();
        let b = store.insert(&under(Some(&root))).await.unwrap();
        let a1 = store.insert(&under(Some(&a))).await.unwrap();
        let other = store.insert(&under(None)).await.unwrap();
        store.insert(&under(Some(&other))).await.unwrap();
        store
            .transition(&b.id, change(TaskState::Dispatching))
            .await
            .unwrap();
        store
            .transition(&b.id, change(TaskState::Failed))
            .await
            .unwrap();

        let tree = store
            .list(TaskFilter {
                root: Some(root.id.clone()),
                ..Default::default()
            })
            .await
            .unwrap();
        let mut ids: Vec<&str> = tree.iter().map(|t| t.id.0.as_str()).collect();
        ids.sort();
        let mut want = vec![
            root.id.0.as_str(),
            a.id.0.as_str(),
            b.id.0.as_str(),
            a1.id.0.as_str(),
        ];
        want.sort();
        assert_eq!(ids, want);
        let open_only = store
            .list(TaskFilter {
                root: Some(root.id.clone()),
                states: Some(vec![TaskState::Failed]),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(open_only.len(), 1);
        assert!(store
            .list(TaskFilter {
                root: Some(TaskId("t_missing".into())),
                ..Default::default()
            })
            .await
            .unwrap()
            .is_empty());

        let counts = store
            .child_counts(vec![root.id.clone(), a.id.clone(), a1.id.clone()])
            .await
            .unwrap();
        assert_eq!(
            counts[&root.id],
            ChildCounts {
                total: 2,
                active: 1,
                waiting: 0,
                failed: 1
            }
        );
        assert_eq!(counts[&a.id].total, 1);
        assert!(!counts.contains_key(&a1.id), "no children, no entry");
    }

    #[tokio::test]
    async fn tasks_are_found_by_what_they_are_bound_to() {
        let store = SqliteTaskStore::new(temp_store("bound"));
        let bound = |binding: TaskBinding| {
            let mut t = task("pane:a/b");
            t.binding = binding;
            t
        };
        let session = store
            .insert(&bound(TaskBinding::AgentSession {
                agent_id: "opencode".into(),
                asid: "ses_1".into(),
            }))
            .await
            .unwrap();
        let pane = store
            .insert(&bound(TaskBinding::Pane {
                session_id: "default".into(),
                pane_id: "%3".into(),
                tab_id: None,
                shell_pid: Some(9),
                agent_id: None,
                agent_job: None,
                model: None,
                variant: None,
                agent_session_id: None,
            }))
            .await
            .unwrap();
        store.insert(&bound(TaskBinding::None)).await.unwrap();
        let only = |filter: TaskFilter| {
            let store = &store;
            async move {
                store
                    .list(filter)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|t| t.id)
                    .collect::<Vec<_>>()
            }
        };
        assert_eq!(
            only(TaskFilter {
                asid: Some("ses_1".into()),
                ..Default::default()
            })
            .await,
            vec![session.id.clone()]
        );
        assert_eq!(
            only(TaskFilter {
                agent_id: Some("opencode".into()),
                ..Default::default()
            })
            .await,
            vec![session.id.clone()]
        );
        assert_eq!(
            only(TaskFilter {
                pane: Some(("default".into(), "%3".into())),
                ..Default::default()
            })
            .await,
            vec![pane.id]
        );
        assert!(only(TaskFilter {
            pane: Some(("other".into(), "%3".into())),
            ..Default::default()
        })
        .await
        .is_empty());
    }

    #[tokio::test]
    async fn list_filters_by_owner_and_state_newest_first() {
        let store = SqliteTaskStore::new(temp_store("list"));
        let mut older = task("pane:a/1");
        older.updated_ms = 10;
        let mut newer = task("pane:a/2");
        newer.updated_ms = 20;
        let a = store.insert(&older).await.unwrap();
        let b = store.insert(&newer).await.unwrap();
        let mine = store
            .list(TaskFilter {
                created_by: Some(a.created_by.clone()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(mine.len(), 1);
        let queued = store
            .list(TaskFilter {
                states: Some(vec![TaskState::Queued]),
                limit: 10,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(
            queued.iter().map(|t| &t.id).collect::<Vec<_>>(),
            vec![&b.id, &a.id]
        );
        // A transition bumps updated_ms, which moves the older task to the front.
        store
            .transition(&a.id, change(TaskState::Dispatching))
            .await
            .unwrap();
        let all = store.list(TaskFilter::default()).await.unwrap();
        assert_eq!(all[0].id, a.id);
        assert_eq!(all[1].id, b.id);
        let queued = store
            .list(TaskFilter {
                states: Some(vec![TaskState::Queued]),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(queued.len(), 1);
    }
}
