use rusqlite::{params, OptionalExtension};

use super::{Run, Start};
use crate::platform::store::sqlite::{Migration, SqliteStore};

pub(crate) const MIGRATION: Migration = Migration {
    namespace: "orchestration",
    steps: &[
        "CREATE TABLE orchestration_runs (
        id TEXT PRIMARY KEY, owner TEXT NOT NULL, client_ref TEXT NOT NULL,
        request TEXT NOT NULL, created_ms INTEGER NOT NULL, task_id TEXT,
        UNIQUE(owner, client_ref));",
        "ALTER TABLE orchestration_runs ADD COLUMN state_json TEXT;",
        "CREATE TABLE IF NOT EXISTS session_parent_links (
        child_asid TEXT PRIMARY KEY,
        parent_asid TEXT NOT NULL,
        task_id TEXT,
        updated_ms INTEGER NOT NULL);",
    ],
};

fn row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Run> {
    let request_str: String = row.get(2)?;
    let request: Start = serde_json::from_str(&request_str).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Text, Box::new(error))
    })?;
    let state_json: Option<String> = row.get(5)?;
    let state = match state_json {
        Some(raw) if !raw.trim().is_empty() => serde_json::from_str(&raw).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                5,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?,
        _ => super::RunState::for_request(&request),
    };
    Ok(Run {
        id: row.get(0)?,
        owner: row.get(1)?,
        request,
        created_ms: row.get::<_, i64>(3)? as u64,
        task_id: row.get(4)?,
        state,
    })
}

/// Reserve before launching anything. Only the caller that inserted may dispatch.
/// Repeated requests return the same run, even after a crash during dispatch.
pub(super) async fn reserve(
    db: &SqliteStore,
    owner: String,
    request: Start,
) -> anyhow::Result<(Run, bool)> {
    db.call(move |db| {
        let id = format!("o_{}", uuid::Uuid::new_v4());
        let now = crate::tasks::domain::now_ms() as i64;
        let initial_state = super::RunState::for_request(&request);
        let state_json = serde_json::to_string(&initial_state)?;
        let fresh = db.execute(
            "INSERT INTO orchestration_runs(id,owner,client_ref,request,created_ms,state_json)
             VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(owner,client_ref) DO NOTHING",
            params![
                id,
                owner,
                request.client_ref,
                serde_json::to_string(&request)?,
                now,
                state_json
            ],
        )? == 1;
        let run = db.query_row(
            "SELECT id,owner,request,created_ms,task_id,state_json FROM orchestration_runs WHERE owner=?1 AND client_ref=?2",
            params![owner, request.client_ref],
            row,
        )?;
        Ok((run, fresh))
    })
    .await
}

pub(super) async fn save_state(
    db: &SqliteStore,
    id: String,
    state: super::RunState,
) -> anyhow::Result<()> {
    db.call(move |db| {
        let json = serde_json::to_string(&state)?;
        db.execute(
            "UPDATE orchestration_runs SET state_json=?2 WHERE id=?1",
            params![id, json],
        )?;
        Ok(())
    })
    .await
}

pub(super) async fn set_task_id(
    db: &SqliteStore,
    id: String,
    task_id: String,
) -> anyhow::Result<()> {
    db.call(move |db| {
        db.execute(
            "UPDATE orchestration_runs SET task_id=?2 WHERE id=?1",
            params![id, task_id],
        )?;
        Ok(())
    })
    .await
}

pub(super) async fn read(db: &SqliteStore, id: String) -> anyhow::Result<Option<Run>> {
    db.call(move |db| {
        Ok(db
            .query_row(
                "SELECT id,owner,request,created_ms,task_id,state_json FROM orchestration_runs WHERE id=?1",
                [id],
                row,
            )
            .optional()?)
    })
    .await
}

pub(super) async fn session_has_run(db: &SqliteStore, asid: &str) -> anyhow::Result<bool> {
    let asid = asid.to_owned();
    db.call(move |db| {
        let count: i64 = db.query_row(
            "SELECT COUNT(1) FROM orchestration_runs
             WHERE json_extract(state_json, '$.coder_asid') = ?1
                OR json_extract(request, '$.session_id') = ?1
                OR json_extract(request, '$.asid') = ?1",
            params![asid],
            |r| r.get(0),
        )?;
        Ok(count > 0)
    })
    .await
}

pub(crate) async fn latest_for_caller(
    db: &SqliteStore,
    asid: Option<&str>,
    parent_task_id: Option<&str>,
) -> anyhow::Result<Option<Run>> {
    let asid = asid
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let task_id = parent_task_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if asid.is_none() && task_id.is_none() {
        return Ok(None);
    }
    db.call(move |db| {
        Ok(db
            .query_row(
                "SELECT id,owner,request,created_ms,task_id,state_json
                 FROM orchestration_runs
                 WHERE (?1 IS NOT NULL AND task_id = ?1)
                    OR (?2 IS NOT NULL AND (
                        json_extract(state_json, '$.coder_asid') = ?2
                        OR json_extract(request, '$.session_id') = ?2
                        OR json_extract(request, '$.asid') = ?2
                    ))
                 ORDER BY created_ms DESC, id DESC
                 LIMIT 1",
                params![task_id, asid],
                row,
            )
            .optional()?)
    })
    .await
}

pub(super) async fn list(db: &SqliteStore) -> anyhow::Result<Vec<Run>> {
    db.call(move |db| {
        let mut query = db.prepare(
            "SELECT id,owner,request,created_ms,task_id,state_json FROM orchestration_runs ORDER BY created_ms DESC,id LIMIT 100",
        )?;
        let rows = query.query_map([], row)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    })
    .await
}

pub(super) async fn by_ref(
    db: &SqliteStore,
    owner: String,
    reference: String,
) -> anyhow::Result<Option<Run>> {
    db.call(move |db| {
        Ok(db
            .query_row(
                "SELECT id,owner,request,created_ms,task_id,state_json FROM orchestration_runs WHERE owner=?1 AND client_ref=?2",
                params![owner, reference],
                row,
            )
            .optional()?)
    })
    .await
}

/// Recover the binding from the task's durable client reference. Never launch a
/// replacement when a dispatch acknowledgement was lost.
pub(super) async fn recover(db: &SqliteStore, run: Run) -> anyhow::Result<Run> {
    db.call(move |db| {
        let mut run = run;
        if run.task_id.is_none() {
            let owner = serde_json::to_string(&crate::tasks::domain::TaskPrincipal {
                kind: crate::tasks::domain::PrincipalKind::Device,
                id: run.owner.clone(),
            })?;
            let exact_ref = run.task_ref();
            let failover_like = format!("{exact_ref}:failover:%");
            run.task_id = db
                .query_row(
                    "SELECT id FROM tasks WHERE (client_ref=?1 OR client_ref LIKE ?2) AND created_by=?3 AND parent_task_id IS NULL ORDER BY created_ms DESC LIMIT 1",
                    params![exact_ref, failover_like, owner],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(task) = &run.task_id {
                db.execute(
                    "UPDATE orchestration_runs SET task_id=?2 WHERE id=?1 AND task_id IS NULL",
                    params![run.id, task],
                )?;
            }
        }
        Ok(run)
    })
    .await
}

pub(crate) async fn record_session_parent(
    db: &SqliteStore,
    child_asid: String,
    parent_asid: String,
    task_id: Option<String>,
    updated_ms: u64,
) -> anyhow::Result<()> {
    let child = child_asid.trim().to_string();
    let parent = parent_asid.trim().to_string();
    if child.is_empty() || parent.is_empty() || child == parent {
        return Ok(());
    }
    db.call(move |db| {
        db.execute(
            "INSERT INTO session_parent_links(child_asid, parent_asid, task_id, updated_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(child_asid) DO UPDATE SET
               parent_asid = excluded.parent_asid,
               task_id = COALESCE(excluded.task_id, session_parent_links.task_id),
               updated_ms = excluded.updated_ms",
            params![child, parent, task_id, updated_ms as i64],
        )?;
        Ok(())
    })
    .await
}

pub(crate) async fn all_session_parents(
    db: &SqliteStore,
) -> anyhow::Result<std::collections::HashMap<String, String>> {
    db.call(|db| {
        let mut stmt =
            db.prepare("SELECT child_asid, parent_asid FROM session_parent_links LIMIT 2000")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut map = std::collections::HashMap::new();
        for item in rows {
            let (child, parent) = item?;
            if !child.is_empty() && !parent.is_empty() && child != parent {
                map.insert(child, parent);
            }
        }
        Ok(map)
    })
    .await
}
