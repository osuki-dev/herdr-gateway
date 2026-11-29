//! What a session's subagents spent, rolled into its total.
//!
//! OpenCode's `task` tool runs a subagent as a child session: `parent_id`
//! names the session whose agent started it, and the parent's own totals
//! do not include it. A fork of a conversation is also a session, but it
//! carries `fork_session_id` and is an independent line of work: it is never
//! counted. Read from OpenCode's own store read-only (`session_v2`), so the
//! rollup survives a Gateway restart; a child OpenCode deleted keeps the
//! share last read for it (`agents::child_usage`). A store this Gateway
//! cannot open (OpenCode on another computer) leaves totals as OpenCode
//! reports them.

use crate::agents::child_usage::{self, Live};
use crate::agents::domain::{AgentSessionInfo, TokensUsage};

/// The agent whose sessions' children are retained.
const KIND: &str = "opencode";

/// Subagent levels followed below a session.
const MAX_DEPTH: i64 = 8;
/// Sessions a single read looks at.
const MAX_ROOTS: usize = 256;

/// Each of `ids`' subagents, transitively, with what each spent. Blocking.
fn descendants_in(db: &rusqlite::Connection, ids: &[&str]) -> rusqlite::Result<Live> {
    let ids = &ids[..ids.len().min(MAX_ROOTS)];
    if ids.is_empty() {
        return Ok(Live::new());
    }
    let roots = vec!["?"; ids.len()].join(",");
    let sql = format!(
        "WITH RECURSIVE spawned(root, id, depth) AS (
             SELECT parent_id, id, 1 FROM session_v2
             WHERE parent_id IN ({roots}) AND fork_session_id IS NULL
             UNION
             SELECT spawned.root, s.id, spawned.depth + 1 FROM session_v2 s
             JOIN spawned ON s.parent_id = spawned.id
             WHERE s.fork_session_id IS NULL AND spawned.depth < {MAX_DEPTH}
         )
         SELECT spawned.root, s.id, s.tokens_input, s.tokens_output,
                s.tokens_reasoning, s.tokens_cache_read, s.tokens_cache_write
         FROM (SELECT DISTINCT root, id FROM spawned) spawned
         JOIN session_v2 s ON s.id = spawned.id"
    );
    let mut select = db.prepare(&sql)?;
    let rows = select.query_map(rusqlite::params_from_iter(ids), |row| {
        let n = |i| row.get::<_, i64>(i).map(|v| v.max(0) as u64);
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            TokensUsage {
                input: n(2)?,
                output: n(3)?,
                reasoning: Some(n(4)?),
                cache_read: Some(n(5)?),
                cache_write: Some(n(6)?),
                subagents: None,
            },
        ))
    })?;
    let mut live = Live::new();
    for row in rows {
        let (root, child, spent) = row?;
        live.entry(root).or_default().push((child, spent));
    }
    Ok(live)
}

/// The sessions whose agent spawned `id`, nearest first (a fork ends the
/// chain: work below it is the fork's own). Blocking.
fn spawners_in(db: &rusqlite::Connection, id: &str) -> rusqlite::Result<Vec<String>> {
    let mut chain = Vec::new();
    let mut current = id.to_owned();
    for _ in 0..MAX_DEPTH {
        let parent: Option<String> = db
            .query_row(
                "SELECT parent_id FROM session_v2 WHERE id = ?1 AND fork_session_id IS NULL",
                [&current],
                |row| row.get(0),
            )
            .or_else(|error| match error {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                error => Err(error),
            })?;
        let Some(parent) = parent else { break };
        chain.push(parent.clone());
        current = parent;
    }
    Ok(chain)
}

async fn blocking<T: Send + 'static>(
    job: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<T> + Send + 'static,
) -> Option<T> {
    tokio::task::spawn_blocking(move || {
        let db = crate::search::sources::opencode::open().ok()?;
        job(&db).ok()
    })
    .await
    .ok()
    .flatten()
}

/// Add each session's subagents to the totals OpenCode reported for it.
pub(crate) async fn roll_up(sessions: &mut [AgentSessionInfo]) {
    let ids: Vec<String> = sessions.iter().map(|info| info.asid.0.clone()).collect();
    let read = ids.clone();
    // Unreadable now: the children counted before still count.
    let live = blocking(move |db| {
        descendants_in(db, &read.iter().map(String::as_str).collect::<Vec<_>>())
    })
    .await
    .unwrap_or_default();
    let children = child_usage::totals(KIND, ids, live).await;
    for info in sessions {
        if let Some(children) = children.get(&info.asid.0) {
            let own = info.tokens.clone().unwrap_or_default();
            info.tokens = Some(own.with_subagents(children));
        }
    }
}

/// When `id` spent: its own subagents' totals, and the sessions above it
/// that spawned it with theirs (each own total as OpenCode stores it), so
/// their rolled totals can be published too.
pub(crate) async fn after_spend(id: &str) -> (Option<TokensUsage>, Vec<(String, TokensUsage)>) {
    let read = id.to_owned();
    let Some((spawners, live)) = blocking(move |db| {
        let mut spawners = Vec::new();
        for spawner in spawners_in(db, &read)? {
            let own = db.query_row(
                "SELECT tokens_input, tokens_output, tokens_reasoning, tokens_cache_read,
                        tokens_cache_write FROM session_v2 WHERE id = ?1",
                [&spawner],
                |row| {
                    let n = |i| row.get::<_, i64>(i).map(|v| v.max(0) as u64);
                    Ok(TokensUsage {
                        input: n(0)?,
                        output: n(1)?,
                        reasoning: Some(n(2)?),
                        cache_read: Some(n(3)?),
                        cache_write: Some(n(4)?),
                        subagents: None,
                    })
                },
            )?;
            spawners.push((spawner, own));
        }
        let mut roots: Vec<&str> = spawners.iter().map(|(id, _)| id.as_str()).collect();
        roots.push(&read);
        let live = descendants_in(db, &roots)?;
        Ok((spawners, live))
    })
    .await
    else {
        return (None, Vec::new());
    };
    let mut roots: Vec<String> = spawners.iter().map(|(id, _)| id.clone()).collect();
    roots.push(id.to_owned());
    let mut children = child_usage::totals(KIND, roots, live).await;
    let above = spawners
        .into_iter()
        .filter_map(|(spawner, own)| {
            let below = children.get(&spawner)?;
            Some((spawner, own.with_subagents(below)))
        })
        .collect();
    (children.remove(id), above)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A store in OpenCode's shape: a session, the subagent its `task` tool
    /// started, that subagent's own subagent, and a user fork of the
    /// session (which also names it as parent).
    fn store() -> rusqlite::Connection {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE session_v2 (id TEXT PRIMARY KEY, parent_id TEXT, fork_session_id TEXT,
                tokens_input INTEGER NOT NULL, tokens_output INTEGER NOT NULL,
                tokens_reasoning INTEGER NOT NULL, tokens_cache_read INTEGER NOT NULL,
                tokens_cache_write INTEGER NOT NULL);
             INSERT INTO session_v2 VALUES
                ('root', NULL, NULL, 1000, 100, 10, 5000, 50),
                ('task', 'root', NULL, 20, 2, 0, 300, 3),
                ('nested', 'task', NULL, 4, 1, 0, 40, 0),
                ('fork', 'root', 'root', 7000, 700, 70, 9000, 90);",
        )
        .unwrap();
        db
    }

    #[tokio::test]
    async fn a_session_counts_its_subagents_once_each_never_a_fork_and_keeps_deleted_ones() {
        let db = store();
        let retained = child_usage::test_store();
        let ids = ["root", "task", "fork"];
        let settle = |live| {
            let parents = ids.iter().map(|id| id.to_string()).collect();
            child_usage::settle(&retained, KIND, parents, live)
        };
        let children = settle(descendants_in(&db, &ids).unwrap()).await.unwrap();
        let root = &children["root"];
        assert_eq!(
            (root.input, root.output, root.cache_read),
            (24, 3, Some(340))
        );
        assert_eq!(children["task"].input, 4);
        assert!(!children.contains_key("fork"));
        let own = TokensUsage {
            input: 1000,
            output: 100,
            ..TokensUsage::default()
        };
        let total = own.with_subagents(root);
        assert_eq!((total.input, total.output), (1024, 103));
        assert_eq!(total.subagents.unwrap().input, 24);
        // Spend below `nested` reaches both sessions that spawned it; a
        // fork's spend reaches none.
        assert_eq!(spawners_in(&db, "nested").unwrap(), ["task", "root"]);
        assert!(spawners_in(&db, "fork").unwrap().is_empty());
        // OpenCode deleting the subagent (and the one below it) leaves the
        // root's total as it was.
        db.execute_batch("DELETE FROM session_v2 WHERE id IN ('task', 'nested')")
            .unwrap();
        let children = settle(descendants_in(&db, &ids).unwrap()).await.unwrap();
        assert_eq!((children["root"].input, children["root"].output), (24, 3));
        assert!(!children.contains_key("fork"));
        // A deleted root takes its children's shares with it.
        child_usage::forget(&retained, KIND, "root").await;
        assert!(!settle(Live::new()).await.unwrap().contains_key("root"));
    }
}
