//! The last known spend of each subagent child counted in a parent's total,
//! so a child the agent deleted (or whose transcript is gone) keeps its
//! share instead of shrinking the parent. Only children an adapter actually
//! counted are written; a readable child replaces its row, never adds to it.
//! A parent's rows go when the parent session is deleted.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

use crate::agents::domain::TokensUsage;
use crate::platform::store::sqlite::{Migration, SqliteStore};

pub(crate) const MIGRATION: Migration = Migration {
    namespace: "child_usage",
    steps: &["CREATE TABLE child_usage (
            agent_id TEXT NOT NULL,
            parent TEXT NOT NULL,
            child TEXT NOT NULL,
            input INTEGER NOT NULL,
            output INTEGER NOT NULL,
            reasoning INTEGER,
            cache_read INTEGER,
            cache_write INTEGER,
            updated_ms INTEGER NOT NULL,
            PRIMARY KEY (agent_id, parent, child)
        );
        CREATE INDEX child_usage_updated ON child_usage(updated_ms);"],
};

/// Children kept per parent (any beyond still count while readable).
pub(crate) const MAX_CHILDREN: usize = 256;
/// Rows kept in all; the least recently changed go first.
const MAX_ROWS: i64 = 65_536;

/// Each parent's counted children with what each has spent now.
pub(crate) type Live = HashMap<String, Vec<(String, TokensUsage)>>;

static STORE: OnceLock<Arc<SqliteStore>> = OnceLock::new();

/// Keep rows in `db` from now on.
pub(crate) fn attach(db: Arc<SqliteStore>) {
    let _ = STORE.set(db);
}

fn sum<'a>(spent: impl IntoIterator<Item = &'a TokensUsage>) -> Option<TokensUsage> {
    spent.into_iter().fold(None, |total, spent| {
        Some(
            total
                .unwrap_or_default()
                .moved_on(&TokensUsage::default(), spent),
        )
    })
}

fn opt(value: Option<u64>) -> Option<i64> {
    value.map(|v| v.min(i64::MAX as u64) as i64)
}

/// Every parent in `parents`' children total: `live` for those readable now
/// (written over their rows), their rows for those counted before and no
/// longer readable. Parents with neither are absent.
pub(crate) async fn settle(
    db: &SqliteStore,
    agent: &'static str,
    parents: Vec<String>,
    live: Live,
) -> anyhow::Result<HashMap<String, TokensUsage>> {
    let now = crate::tasks::domain::now_ms() as i64;
    db.call(move |db| {
        let tx = db.transaction()?;
        let mut wrote = false;
        let mut totals = HashMap::new();
        for parent in &parents {
            let children = live.get(parent).map(Vec::as_slice).unwrap_or_default();
            let mut changed = 0;
            for (child, spent) in children.iter().take(MAX_CHILDREN) {
                changed += tx.execute(
                    "INSERT INTO child_usage (agent_id, parent, child, input, output,
                         reasoning, cache_read, cache_write, updated_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                     ON CONFLICT (agent_id, parent, child) DO UPDATE SET
                         input = excluded.input, output = excluded.output,
                         reasoning = excluded.reasoning, cache_read = excluded.cache_read,
                         cache_write = excluded.cache_write, updated_ms = excluded.updated_ms
                     WHERE input <> excluded.input OR output <> excluded.output
                         OR reasoning IS NOT excluded.reasoning
                         OR cache_read IS NOT excluded.cache_read
                         OR cache_write IS NOT excluded.cache_write",
                    rusqlite::params![
                        agent,
                        parent,
                        child,
                        opt(Some(spent.input)),
                        opt(Some(spent.output)),
                        opt(spent.reasoning),
                        opt(spent.cache_read),
                        opt(spent.cache_write),
                        now
                    ],
                )?;
            }
            if changed > 0 {
                wrote = true;
                tx.execute(
                    "DELETE FROM child_usage WHERE agent_id = ?1 AND parent = ?2 AND child NOT IN
                     (SELECT child FROM child_usage WHERE agent_id = ?1 AND parent = ?2
                      ORDER BY updated_ms DESC LIMIT ?3)",
                    rusqlite::params![agent, parent, MAX_CHILDREN as i64],
                )?;
            }
            let readable: HashSet<&str> = children.iter().map(|(id, _)| id.as_str()).collect();
            let mut select = tx.prepare_cached(
                "SELECT child, input, output, reasoning, cache_read, cache_write
                 FROM child_usage WHERE agent_id = ?1 AND parent = ?2",
            )?;
            let retained = select
                .query_map(rusqlite::params![agent, parent], |row| {
                    let n = |i| {
                        row.get::<_, Option<i64>>(i)
                            .map(|v| v.map(|v| v.max(0) as u64))
                    };
                    Ok((
                        row.get::<_, String>(0)?,
                        TokensUsage {
                            input: n(1)?.unwrap_or(0),
                            output: n(2)?.unwrap_or(0),
                            reasoning: n(3)?,
                            cache_read: n(4)?,
                            cache_write: n(5)?,
                            subagents: None,
                        },
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let gone = retained
                .iter()
                .filter(|(child, _)| !readable.contains(child.as_str()))
                .map(|(_, spent)| spent);
            if let Some(total) = sum(children.iter().map(|(_, spent)| spent).chain(gone)) {
                totals.insert(parent.clone(), total);
            }
        }
        if wrote {
            tx.execute(
                "DELETE FROM child_usage WHERE rowid IN
                 (SELECT rowid FROM child_usage ORDER BY updated_ms DESC LIMIT -1 OFFSET ?1)",
                [MAX_ROWS],
            )?;
        }
        tx.commit()?;
        Ok(totals)
    })
    .await
}

/// [`settle`] in the store this Gateway keeps; without one (or when it
/// fails), what is readable now.
pub(crate) async fn totals(
    agent: &'static str,
    parents: Vec<String>,
    live: Live,
) -> HashMap<String, TokensUsage> {
    if let Some(db) = STORE.get() {
        match settle(db, agent, parents, live.clone()).await {
            Ok(totals) => return totals,
            Err(error) => tracing::warn!(agent, "subagent usage not retained: {error:#}"),
        }
    }
    live.iter()
        .filter_map(|(parent, children)| {
            Some((
                parent.clone(),
                sum(children.iter().map(|(_, spent)| spent))?,
            ))
        })
        .collect()
}

/// Drop what `parent`'s children were last known to spend.
pub(crate) async fn forget(db: &SqliteStore, agent: &str, parent: &str) {
    let (agent, parent) = (agent.to_owned(), parent.to_owned());
    let deleted = db
        .call(move |db| {
            db.execute(
                "DELETE FROM child_usage WHERE agent_id = ?1 AND parent = ?2",
                rusqlite::params![agent, parent],
            )?;
            Ok(())
        })
        .await;
    if let Err(error) = deleted {
        tracing::warn!("subagent usage of a deleted session not forgotten: {error:#}");
    }
}

/// [`forget`] in the store this Gateway keeps.
pub(crate) async fn forget_parent(agent: &str, parent: &str) {
    if let Some(db) = STORE.get() {
        forget(db, agent, parent).await;
    }
}

/// A fresh store holding only these rows.
#[cfg(test)]
pub(crate) fn test_store() -> Arc<SqliteStore> {
    let dir = crate::test_state_dir().join(format!("child-usage-{}", uuid::Uuid::new_v4()));
    SqliteStore::open(&dir.join("gateway.sqlite3"), None, &[MIGRATION]).unwrap()
}
