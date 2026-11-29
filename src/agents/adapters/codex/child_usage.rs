//! What a thread's subagents spent, rolled into its total.
//!
//! Codex records the threads an agent spawns (`spawn_agent`) as edges in its
//! state database (`state_*.sqlite`, `thread_spawn_edges`); a parent's own
//! `total_token_usage` does not include them. A user fork or resume is a
//! thread of its own with no spawn edge, so it is never counted. A child's
//! total is its live usage when this Gateway follows it, else the last
//! `token_count` in its rollout, so the rollup survives a restart; a child
//! whose thread or rollout is gone keeps the share last read for it
//! (`agents::child_usage`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Instant, SystemTime};

use crate::agents::domain::TokensUsage;

/// Spawn levels followed below a thread, and threads counted under one.
const MAX_DEPTH: i64 = 8;
const MAX_CHILDREN: i64 = 256;
/// How much of a rollout's end is read for its last `token_count`.
const TAIL_BYTES: u64 = 4 * 1024 * 1024;
/// How long the set of threads that spawned any is reused.
const PARENTS_TTL: std::time::Duration = std::time::Duration::from_secs(10);

/// The newest state database in `home`.
fn state_db(home: &Path) -> Option<PathBuf> {
    std::fs::read_dir(home)
        .ok()?
        .filter_map(|entry| {
            let name = entry.ok()?.file_name().into_string().ok()?;
            let version: u32 = name
                .strip_prefix("state_")?
                .strip_suffix(".sqlite")?
                .parse()
                .ok()?;
            Some((version, home.join(name)))
        })
        .max()
        .map(|(_, path)| path)
}

fn open(home: &Path) -> Option<rusqlite::Connection> {
    let db = rusqlite::Connection::open_with_flags(
        state_db(home)?,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    db.busy_timeout(std::time::Duration::from_secs(1)).ok()?;
    Some(db)
}

/// Every thread `id`'s agent spawned, transitively, with its rollout.
fn spawned_in(db: &rusqlite::Connection, id: &str) -> rusqlite::Result<Vec<(String, PathBuf)>> {
    let mut select = db.prepare(&format!(
        "WITH RECURSIVE spawned(id, depth) AS (
             SELECT child_thread_id, 1 FROM thread_spawn_edges WHERE parent_thread_id = ?1
             UNION
             SELECT e.child_thread_id, spawned.depth + 1 FROM thread_spawn_edges e
             JOIN spawned ON e.parent_thread_id = spawned.id
             WHERE spawned.depth < {MAX_DEPTH}
         )
         SELECT DISTINCT t.id, t.rollout_path FROM spawned JOIN threads t ON t.id = spawned.id
         LIMIT {MAX_CHILDREN}"
    ))?;
    let rows = select.query_map([id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            PathBuf::from(row.get::<_, String>(1)?),
        ))
    })?;
    rows.collect()
}

/// The threads whose agent spawned `id`, nearest first.
fn spawners_in(db: &rusqlite::Connection, id: &str) -> rusqlite::Result<Vec<String>> {
    let mut chain = Vec::new();
    let mut current = id.to_owned();
    for _ in 0..MAX_DEPTH {
        let parent: Option<String> = match db.query_row(
            "SELECT parent_thread_id FROM thread_spawn_edges WHERE child_thread_id = ?1",
            [&current],
            |row| row.get(0),
        ) {
            Ok(parent) => Some(parent),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(error) => return Err(error),
        };
        let Some(parent) = parent.filter(|parent| !chain.contains(parent)) else {
            break;
        };
        chain.push(parent.clone());
        current = parent;
    }
    Ok(chain)
}

/// A rollout's last cumulative total, kept while the file is unchanged.
fn rollout_total(path: &Path) -> Option<TokensUsage> {
    type Seen = HashMap<PathBuf, (u64, SystemTime, Option<TokensUsage>)>;
    static SEEN: Mutex<Option<Seen>> = Mutex::new(None);
    use std::io::{Read as _, Seek as _, SeekFrom};
    let stat = std::fs::metadata(path).ok()?;
    let stamp = (stat.len(), stat.modified().ok()?);
    if let Some((_, _, total)) = SEEN
        .lock()
        .ok()?
        .get_or_insert_with(HashMap::new)
        .get(path)
        .filter(|(len, modified, _)| (*len, *modified) == stamp)
    {
        return total.clone();
    }
    let mut file = std::fs::File::open(path).ok()?;
    let start = stamp.0.saturating_sub(TAIL_BYTES);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut tail = Vec::new();
    file.take(TAIL_BYTES).read_to_end(&mut tail).ok()?;
    let total = tail
        .split(|byte| *byte == b'\n')
        .rev()
        .filter(|line| line.windows(11).any(|w| w == b"token_count"))
        .find_map(|line| {
            let record: serde_json::Value = serde_json::from_slice(line).ok()?;
            let usage = super::rollout_projection::token_usage(&record["payload"]["info"])?;
            super::usage::tokens(&usage["total"])
        });
    let mut seen = SEEN.lock().ok()?;
    let seen = seen.get_or_insert_with(HashMap::new);
    if seen.len() >= 4096 {
        seen.clear();
    }
    seen.insert(path.to_owned(), (stamp.0, stamp.1, total.clone()));
    total
}

/// Whether `id` spawned any thread, from a set reused for [`PARENTS_TTL`],
/// so a session list does not query once per session.
pub(crate) fn may_have_children(home: &Path, id: &str) -> bool {
    type Parents = Option<(Instant, PathBuf, std::collections::HashSet<String>)>;
    static PARENTS: Mutex<Parents> = Mutex::new(None);
    let Ok(mut parents) = PARENTS.lock() else {
        return false;
    };
    let fresh = parents
        .as_ref()
        .is_some_and(|(at, at_home, _)| at.elapsed() < PARENTS_TTL && at_home == home);
    if !fresh {
        let set = open(home)
            .and_then(|db| {
                let mut select = db
                    .prepare("SELECT DISTINCT parent_thread_id FROM thread_spawn_edges")
                    .ok()?;
                let ids = select
                    .query_map([], |row| row.get::<_, String>(0))
                    .ok()?
                    .collect::<Result<_, _>>()
                    .ok()?;
                Some(ids)
            })
            .unwrap_or_default();
        *parents = Some((Instant::now(), home.to_owned(), set));
    }
    parents.as_ref().is_some_and(|(_, _, set)| set.contains(id))
}

/// The threads `id`'s agent spawned, transitively, each once with what it
/// spent; `live` answers for a thread this Gateway follows. A thread with
/// neither a live total nor a readable rollout is left out. Blocking.
pub(crate) fn spawned(
    home: &Path,
    id: &str,
    live: &HashMap<String, TokensUsage>,
) -> Vec<(String, TokensUsage)> {
    if !may_have_children(home, id) {
        return Vec::new();
    }
    let Some(children) = open(home).and_then(|db| spawned_in(&db, id).ok()) else {
        return Vec::new();
    };
    children
        .into_iter()
        .filter_map(|(child, rollout)| {
            let spent = live
                .get(&child)
                .cloned()
                .or_else(|| rollout_total(&rollout))?;
            Some((child, spent))
        })
        .collect()
}

/// The threads whose agent spawned `id`, nearest first. Blocking.
pub(crate) fn spawners(home: &Path, id: &str) -> Vec<String> {
    open(home)
        .and_then(|db| spawners_in(&db, id).ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A thread that spawned a worker, which spawned its own, and a user
    /// fork of the thread (no spawn edge), each with its rollout.
    #[tokio::test]
    async fn a_thread_counts_what_its_agents_spawned_once_each_never_a_fork() {
        let home =
            std::env::temp_dir().join(format!("muqun-codex-children-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&home).unwrap();
        let rollout = |name: &str, input: u64| {
            let path = home.join(format!("{name}.jsonl"));
            let counts = serde_json::json!({"input_tokens":input,"cached_input_tokens":0,
                "cache_write_input_tokens":0,"output_tokens":10,"reasoning_output_tokens":0,
                "total_tokens":input + 10});
            let record = serde_json::json!({"type":"event_msg","payload":{"type":"token_count",
                "info":{"total_token_usage":counts,"last_token_usage":counts}}});
            std::fs::write(&path, format!("{record}\n{record}\n")).unwrap();
            path.to_string_lossy().into_owned()
        };
        let db = rusqlite::Connection::open(home.join("state_5.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT NOT NULL);
             CREATE TABLE thread_spawn_edges (parent_thread_id TEXT NOT NULL,
                 child_thread_id TEXT NOT NULL PRIMARY KEY, status TEXT NOT NULL);
             INSERT INTO thread_spawn_edges VALUES ('root', 'worker', 'closed'),
                 ('worker', 'nested', 'open');",
        )
        .unwrap();
        for (id, input) in [
            ("root", 1000),
            ("worker", 20),
            ("nested", 3),
            ("fork", 7000),
        ] {
            db.execute(
                "INSERT INTO threads VALUES (?1, ?2)",
                [id, &rollout(id, input)],
            )
            .unwrap();
        }
        drop(db);
        let retained = crate::agents::child_usage::test_store();
        let total = |id: &str, live: &HashMap<String, TokensUsage>| {
            let children = HashMap::from([(id.to_owned(), spawned(&home, id, live))]);
            crate::agents::child_usage::settle(
                &retained,
                super::super::KIND,
                vec![id.into()],
                children,
            )
        };
        let spent = total("root", &HashMap::new()).await.unwrap()["root"].clone();
        assert_eq!((spent.input, spent.output), (23, 20));
        // A followed thread's live total stands for its rollout's.
        let live = HashMap::from([(
            "nested".to_owned(),
            TokensUsage {
                input: 9,
                ..TokensUsage::default()
            },
        )]);
        assert_eq!(total("root", &live).await.unwrap()["root"].input, 29);
        // A worker whose rollout is gone keeps its share.
        std::fs::remove_file(home.join("worker.jsonl")).unwrap();
        assert_eq!(total("root", &live).await.unwrap()["root"].input, 29);
        // A thread that spent more since replaces its share, never adds to it.
        rollout("nested", 30);
        let spent = total("root", &HashMap::new()).await.unwrap()["root"].clone();
        assert_eq!((spent.input, spent.output), (50, 20));
        assert!(total("fork", &HashMap::new()).await.unwrap().is_empty());
        assert_eq!(spawners(&home, "nested"), ["worker", "root"]);
        std::fs::remove_dir_all(home).unwrap();
    }
}
