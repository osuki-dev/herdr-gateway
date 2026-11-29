//! The model (with its effort in `variant`) last selected in each ACP
//! session -- picked through the Gateway or switched inside the agent while
//! the Gateway held the session -- so a session loaded after a restart comes
//! back on it instead of the agent's default or the transcript's last reply.

use rusqlite::OptionalExtension as _;

use crate::agents::domain::ModelRef;
use crate::platform::store::sqlite::{Migration, SqliteStore};

pub(crate) const MIGRATION: Migration = Migration {
    namespace: "acp_session_models",
    steps: &["CREATE TABLE acp_session_models (
            agent_id TEXT NOT NULL,
            asid TEXT NOT NULL,
            provider_id TEXT NOT NULL,
            model_id TEXT NOT NULL,
            variant TEXT,
            updated_ms INTEGER NOT NULL,
            PRIMARY KEY (agent_id, asid)
        );"],
};

/// Sessions remembered per agent; the oldest choices are dropped first.
const MAX_SESSIONS: i64 = 4096;

/// Failures are logged, never returned: the session itself already switched.
pub(crate) async fn save(db: &SqliteStore, agent: &'static str, asid: &str, model: &ModelRef) {
    let (asid, model) = (asid.to_owned(), model.clone());
    let now = crate::tasks::domain::now_ms() as i64;
    let written = db
        .call(move |db| {
            db.execute(
                "INSERT OR REPLACE INTO acp_session_models
                 (agent_id, asid, provider_id, model_id, variant, updated_ms)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![
                    agent,
                    asid,
                    model.provider_id,
                    model.model_id,
                    model.variant,
                    now
                ],
            )?;
            db.execute(
                "DELETE FROM acp_session_models WHERE agent_id = ?1 AND asid NOT IN
                 (SELECT asid FROM acp_session_models WHERE agent_id = ?1
                  ORDER BY updated_ms DESC LIMIT ?2)",
                rusqlite::params![agent, MAX_SESSIONS],
            )?;
            Ok(())
        })
        .await;
    if let Err(error) = written {
        tracing::warn!(agent, "ACP session model not remembered: {error:#}");
    }
}

/// The stored choice and when it was made (ms since the epoch).
pub(crate) async fn load(
    db: &SqliteStore,
    agent: &'static str,
    asid: &str,
) -> Option<(ModelRef, u64)> {
    let asid = asid.to_owned();
    db.call(move |db| {
        Ok(db
            .query_row(
                "SELECT provider_id, model_id, variant, updated_ms FROM acp_session_models
                 WHERE agent_id = ?1 AND asid = ?2",
                rusqlite::params![agent, asid],
                |row| {
                    Ok((
                        ModelRef {
                            provider_id: row.get(0)?,
                            model_id: row.get(1)?,
                            variant: row.get(2)?,
                        },
                        row.get::<_, i64>(3)?.max(0) as u64,
                    ))
                },
            )
            .optional()?)
    })
    .await
    .unwrap_or_else(|error| {
        tracing::warn!(agent, "ACP session model not read: {error:#}");
        None
    })
}

/// A turn the Gateway held ended on the stored choice: its reply is no
/// sign of a switch made elsewhere, so the choice is as new as the reply.
pub(crate) async fn touch(db: &SqliteStore, agent: &'static str, asid: &str) {
    let asid = asid.to_owned();
    let now = crate::tasks::domain::now_ms() as i64;
    let written = db
        .call(move |db| {
            db.execute(
                "UPDATE acp_session_models SET updated_ms = ?3 WHERE agent_id = ?1 AND asid = ?2",
                rusqlite::params![agent, asid, now],
            )?;
            Ok(())
        })
        .await;
    if let Err(error) = written {
        tracing::warn!(agent, "ACP session model not refreshed: {error:#}");
    }
}

pub(crate) async fn forget(db: &SqliteStore, agent: &'static str, asid: &str) {
    let asid = asid.to_owned();
    let deleted = db
        .call(move |db| {
            db.execute(
                "DELETE FROM acp_session_models WHERE agent_id = ?1 AND asid = ?2",
                rusqlite::params![agent, asid],
            )?;
            Ok(())
        })
        .await;
    if let Err(error) = deleted {
        tracing::warn!(agent, "ACP session model not forgotten: {error:#}");
    }
}
