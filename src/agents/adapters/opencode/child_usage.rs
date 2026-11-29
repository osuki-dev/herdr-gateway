//! What a session's subagents spent, rolled into its total.
//!
//! OpenCode's `task` tool runs a subagent as a child session: `parent_id`
//! names the session whose agent started it, and the parent's own totals
//! do not include it. A fork of a conversation is also a session, but it
//! carries `fork_session_id` and is an independent line of work: it is never
//! counted. Read from OpenCode's own store read-only (`session_v2`), so the
//! rollup survives a Gateway restart; a child OpenCode deleted is no longer
//! counted. A store this Gateway cannot open (OpenCode on another computer)
//! leaves totals as OpenCode reports them.

use std::collections::HashMap;

use crate::agents::domain::{AgentSessionInfo, TokensUsage};

/// Subagent levels followed below a session.
const MAX_DEPTH: i64 = 8;
/// Sessions a single read looks at.
const MAX_ROOTS: usize = 256;

/// Each of `ids`' subagents' combined totals, transitively, for those that
/// have any. Blocking.
fn descendants_in(
    db: &rusqlite::Connection,
    ids: &[&str],
) -> rusqlite::Result<HashMap<String, TokensUsage>> {
    let ids = &ids[..ids.len().min(MAX_ROOTS)];
    if ids.is_empty() {
        return Ok(HashMap::new());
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
         SELECT spawned.root, sum(s.tokens_input), sum(s.tokens_output),
                sum(s.tokens_reasoning), sum(s.tokens_cache_read), sum(s.tokens_cache_write)
         FROM (SELECT DISTINCT root, id FROM spawned) spawned
         JOIN session_v2 s ON s.id = spawned.id
         GROUP BY spawned.root"
    );
    let mut select = db.prepare(&sql)?;
    let rows = select.query_map(rusqlite::params_from_iter(ids), |row| {
        let n = |i| row.get::<_, i64>(i).map(|v| v.max(0) as u64);
        Ok((
            row.get::<_, String>(0)?,
            TokensUsage {
                input: n(1)?,
                output: n(2)?,
                reasoning: Some(n(3)?),
                cache_read: Some(n(4)?),
                cache_write: Some(n(5)?),
                subagents: None,
            },
        ))
    })?;
    rows.collect()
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
    let Some(children) =
        blocking(move |db| descendants_in(db, &ids.iter().map(String::as_str).collect::<Vec<_>>()))
            .await
    else {
        return;
    };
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
pub(crate) async fn after_spend(
    id: &str,
) -> Option<(Option<TokensUsage>, Vec<(String, TokensUsage)>)> {
    let id = id.to_owned();
    blocking(move |db| {
        let spawners = spawners_in(db, &id)?;
        let mut roots: Vec<&str> = spawners.iter().map(String::as_str).collect();
        roots.push(&id);
        let mut children = descendants_in(db, &roots)?;
        let mut above = Vec::new();
        for spawner in &spawners {
            let own = db.query_row(
                "SELECT tokens_input, tokens_output, tokens_reasoning, tokens_cache_read,
                        tokens_cache_write FROM session_v2 WHERE id = ?1",
                [spawner],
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
            if let Some(below) = children.get(spawner) {
                above.push((spawner.clone(), own.with_subagents(below)));
            }
        }
        Ok((children.remove(&id), above))
    })
    .await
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

    #[test]
    fn a_session_counts_its_subagents_once_each_and_never_a_fork() {
        let db = store();
        let children = descendants_in(&db, &["root", "task", "fork"]).unwrap();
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
    }
}
