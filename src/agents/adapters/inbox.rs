//! Gateway-owned queue of prompts waiting for a session's turn to end.
//!
//! Codex and ACP agents have no inbox of their own, so the Gateway holds one
//! per session and persists non-empty queues in `agent_session_inbox` so they
//! survive Gateway restarts and parked-session reloads. Items use the same
//! JSON shape as OpenCode's `Session.Inbox.Info`, so the App reads every
//! agent's queue with one parser.
use std::collections::HashMap;

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};

use crate::agents::ports::agent::AgentError;
use crate::platform::store::sqlite::{Migration, SqliteStore};

/// Per thread. A queue this long is a stuck session, not a backlog.
const MAX_ITEMS: usize = 64;
const MAX_THREADS: usize = 4096;

pub(crate) const MIGRATION: Migration = Migration {
    namespace: "agent_session_inbox",
    steps: &["CREATE TABLE agent_session_inbox (
        agent_id TEXT NOT NULL,
        session_id TEXT NOT NULL,
        queue_json TEXT NOT NULL,
        updated_ms INTEGER NOT NULL,
        PRIMARY KEY (agent_id, session_id)
    );"],
};

/// Load persisted session queues for `agent_id` (oldest `updated_ms` first so
/// insertion into bounded maps keeps the newest active queues).
pub(crate) async fn load_agent_inboxes<T>(
    db: &SqliteStore,
    agent_id: &'static str,
) -> Vec<(String, Vec<Queued<T>>)>
where
    T: DeserializeOwned + Send + 'static,
{
    let loaded = db
        .call(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT session_id, queue_json FROM agent_session_inbox
                 WHERE agent_id = ?1
                 ORDER BY updated_ms DESC
                 LIMIT ?2",
            )?;
            let rows: Vec<(String, String)> = stmt
                .query_map(rusqlite::params![agent_id, MAX_THREADS as i64], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?
                .collect::<Result<_, _>>()?;
            Ok(rows)
        })
        .await;
    let rows = match loaded {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(
                agent = agent_id,
                "queued session inboxes could not be loaded: {error:#}"
            );
            return Vec::new();
        }
    };
    let mut restored = Vec::with_capacity(rows.len());
    for (session_id, queue_json) in rows.into_iter().rev() {
        match serde_json::from_str::<Vec<Queued<T>>>(&queue_json) {
            Ok(mut items) if !items.is_empty() => {
                items.truncate(MAX_ITEMS);
                restored.push((session_id, items));
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(
                    agent = agent_id,
                    session = %session_id,
                    "persisted session inbox was unreadable and skipped: {error:#}"
                );
            }
        }
    }
    restored
}

/// Persist `serialized_queue` (`None` deletes the row when a session's queue drains).
pub(crate) async fn save_serialized_inbox(
    db: &SqliteStore,
    agent_id: &'static str,
    session_id: &str,
    serialized_queue: Option<String>,
) {
    let session_id = session_id.to_owned();
    let now_ms = crate::tasks::domain::now_ms() as i64;
    let written = db
        .call(move |conn| {
            match serialized_queue {
                Some(queue_json) => {
                    conn.execute(
                        "INSERT OR REPLACE INTO agent_session_inbox(agent_id, session_id, queue_json, updated_ms)
                         VALUES(?1, ?2, ?3, ?4)",
                        rusqlite::params![agent_id, session_id, queue_json, now_ms],
                    )?;
                    conn.execute(
                        "DELETE FROM agent_session_inbox
                         WHERE agent_id = ?1
                           AND session_id NOT IN (
                               SELECT session_id FROM agent_session_inbox
                               WHERE agent_id = ?1
                               ORDER BY updated_ms DESC
                               LIMIT ?2
                           )",
                        rusqlite::params![agent_id, MAX_THREADS as i64],
                    )?;
                }
                None => {
                    conn.execute(
                        "DELETE FROM agent_session_inbox WHERE agent_id = ?1 AND session_id = ?2",
                        rusqlite::params![agent_id, session_id],
                    )?;
                }
            }
            Ok(())
        })
        .await;
    if let Err(error) = written {
        tracing::warn!(
            agent = agent_id,
            "session inbox could not be persisted: {error:#}"
        );
    }
}

/// How an inbox item lists an uploaded file: `{uri, name, mime?}`.
pub(crate) fn file_entry(path: &str, mime: Option<&str>) -> Value {
    let name = std::path::Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("attachment");
    let uri = reqwest::Url::from_file_path(path)
        .map(String::from)
        .unwrap_or_else(|()| format!("file://{path}"));
    let mut entry = json!({ "uri": uri, "name": name });
    if let Some(mime) = mime {
        entry["mime"] = json!(mime);
    }
    entry
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Delivery {
    Queue,
    Steer,
}

impl Delivery {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "queue" => Some(Self::Queue),
            "steer" => Some(Self::Steer),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Queue => "queue",
            Self::Steer => "steer",
        }
    }
}

/// What the manager publishes for a thread's queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InboxSignal {
    /// The queue changed; publish the whole list.
    Changed(String),
    /// A queued item was sent and the transport failed before the agent answered.
    /// It was removed and is not resent; the App must refetch.
    Uncertain(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Queued<T> {
    pub id: String,
    pub created_ms: u64,
    pub delivery: Delivery,
    pub text: String,
    /// `[{uri, name, mime?}]`, as OpenCode lists a prompt's files.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<Value>,
    /// The agent's prepared prompt, validated when it was queued.
    pub input: T,
}

impl<T> Queued<T> {
    fn to_json(&self, thread: &str) -> Value {
        let mut payload = json!({ "text": self.text });
        if !self.files.is_empty() {
            payload["files"] = Value::Array(self.files.clone());
        }
        json!({
            "id": self.id,
            "sessionID": thread,
            "timeCreated": self.created_ms,
            "type": "user",
            "payload": payload,
            "delivery": self.delivery.as_str(),
        })
    }
}

pub(crate) struct Inbox<T> {
    queues: HashMap<String, Vec<Queued<T>>>,
}

impl<T> Default for Inbox<T> {
    fn default() -> Self {
        Self {
            queues: HashMap::new(),
        }
    }
}

impl<T> Inbox<T> {
    pub(crate) fn push(&mut self, thread: &str, item: Queued<T>) -> Result<(), AgentError> {
        if self.queues.len() >= MAX_THREADS && !self.queues.contains_key(thread) {
            return Err(AgentError::NotAvailable(
                "queued-prompt capacity exhausted".into(),
            ));
        }
        let queue = self.queues.entry(thread.into()).or_default();
        if queue.len() >= MAX_ITEMS {
            return Err(AgentError::InvalidRequest(format!(
                "{MAX_ITEMS} prompts are already waiting; send or cancel one first"
            )));
        }
        queue.push(item);
        Ok(())
    }

    /// The item a normally completed turn hands to the agent next: the oldest one
    /// marked to send now (the App shows it as "Next"), else the oldest queued.
    pub(crate) fn next(&self, thread: &str) -> Option<&Queued<T>> {
        let queue = self.queues.get(thread)?;
        queue
            .iter()
            .find(|item| item.delivery == Delivery::Steer)
            .or_else(|| queue.first())
    }

    pub(crate) fn get(&self, thread: &str, id: &str) -> Option<&Queued<T>> {
        self.queues.get(thread)?.iter().find(|item| item.id == id)
    }

    pub(crate) fn remove(&mut self, thread: &str, id: &str) -> Option<Queued<T>> {
        let queue = self.queues.get_mut(thread)?;
        let index = queue.iter().position(|item| item.id == id)?;
        let item = queue.remove(index);
        if queue.is_empty() {
            self.queues.remove(thread);
        }
        Some(item)
    }

    /// False when the item is not (or no longer) queued.
    pub(crate) fn set_delivery(&mut self, thread: &str, id: &str, delivery: Delivery) -> bool {
        let Some(item) = self
            .queues
            .get_mut(thread)
            .and_then(|queue| queue.iter_mut().find(|item| item.id == id))
        else {
            return false;
        };
        item.delivery = delivery;
        true
    }

    /// True when anything was dropped.
    pub(crate) fn clear(&mut self, thread: &str) -> bool {
        self.queues.remove(thread).is_some()
    }

    pub(crate) fn items(&self, thread: &str) -> Vec<Value> {
        self.queues
            .get(thread)
            .map(|queue| queue.iter().map(|item| item.to_json(thread)).collect())
            .unwrap_or_default()
    }

    pub(crate) fn is_empty(&self, thread: &str) -> bool {
        self.queues.get(thread).is_none_or(Vec::is_empty)
    }

    /// Replace a thread's queue only when it is currently empty (used when
    /// restoring persisted queues so live mutations win).
    pub(crate) fn restore_if_empty(&mut self, thread: &str, mut items: Vec<Queued<T>>) -> bool {
        if items.is_empty() || !self.is_empty(thread) {
            return false;
        }
        if self.queues.len() >= MAX_THREADS && !self.queues.contains_key(thread) {
            return false;
        }
        items.truncate(MAX_ITEMS);
        self.queues.insert(thread.into(), items);
        true
    }

    /// Snapshot a thread's queue as serialized JSON (`None` when empty) while
    /// holding the inbox lock so SQLite writes reflect the exact post-lock state.
    pub(crate) fn serialized_thread(&self, thread: &str) -> Option<String>
    where
        T: Serialize,
    {
        let queue = self.queues.get(thread).filter(|q| !q.is_empty())?;
        serde_json::to_string(queue).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, delivery: Delivery) -> Queued<()> {
        Queued {
            id: id.into(),
            created_ms: 1,
            delivery,
            text: id.into(),
            files: Vec::new(),
            input: (),
        }
    }

    #[test]
    fn next_delivers_send_now_items_before_queued_items_in_order() {
        let mut inbox = Inbox::default();
        inbox.push("t", item("first", Delivery::Queue)).unwrap();
        inbox.push("t", item("second", Delivery::Queue)).unwrap();
        inbox.push("t", item("steer", Delivery::Steer)).unwrap();
        let mut order = Vec::new();
        while let Some(next) = inbox.next("t").map(|item| item.id.clone()) {
            inbox.remove("t", &next).unwrap();
            order.push(next);
        }
        assert_eq!(order, ["steer", "first", "second"]);
        assert!(inbox.items("t").is_empty());
        assert!(!inbox.clear("t"), "an emptied queue leaves no entry");
    }

    #[test]
    fn cancel_and_delivery_changes_need_a_queued_item() {
        let mut inbox = Inbox::default();
        inbox.push("t", item("a", Delivery::Queue)).unwrap();
        assert!(inbox.set_delivery("t", "a", Delivery::Steer));
        assert_eq!(inbox.items("t")[0]["delivery"], "steer");
        assert!(!inbox.set_delivery("t", "missing", Delivery::Queue));
        assert!(!inbox.set_delivery("other", "a", Delivery::Queue));
        assert!(inbox.remove("other", "a").is_none());
        assert!(inbox.remove("t", "a").is_some());
        assert!(inbox.remove("t", "a").is_none(), "already gone");
    }

    #[test]
    fn a_full_queue_refuses_more_without_dropping_what_it_holds() {
        let mut inbox = Inbox::default();
        for n in 0..MAX_ITEMS {
            inbox
                .push("t", item(&n.to_string(), Delivery::Queue))
                .unwrap();
        }
        assert!(inbox.push("t", item("over", Delivery::Queue)).is_err());
        assert_eq!(inbox.items("t").len(), MAX_ITEMS);
        assert!(inbox.push("u", item("other", Delivery::Queue)).is_ok());
    }

    #[test]
    fn items_use_the_opencode_inbox_shape_with_files() {
        let mut inbox = Inbox::default();
        let mut queued = item("inbox_1", Delivery::Queue);
        queued.text = "Look at this".into();
        queued.created_ms = 1_789_000_000_000;
        queued.files = vec![json!({"uri":"file:///up/a.png","name":"a.png","mime":"image/png"})];
        inbox.push("thread-1", queued).unwrap();
        inbox
            .push("thread-1", item("bare", Delivery::Steer))
            .unwrap();
        let items = inbox.items("thread-1");
        assert_eq!(
            items[0],
            json!({
                "id": "inbox_1",
                "sessionID": "thread-1",
                "timeCreated": 1_789_000_000_000_u64,
                "type": "user",
                "payload": {
                    "text": "Look at this",
                    "files": [{"uri":"file:///up/a.png","name":"a.png","mime":"image/png"}]
                },
                "delivery": "queue"
            })
        );
        assert!(items[1]["payload"].get("files").is_none());
        assert_eq!(items[1]["delivery"], "steer");
    }

    #[tokio::test]
    async fn persisted_inboxes_round_trip_across_sqlite_reopen_and_delete_when_empty() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("store.sqlite3");
        {
            let db = SqliteStore::open(&db_path, None, &[MIGRATION]).unwrap();
            let mut inbox = Inbox::<Value>::default();
            let mut first = Queued {
                id: "inbox_1".into(),
                created_ms: 100,
                delivery: Delivery::Queue,
                text: "first queued prompt".into(),
                files: vec![file_entry("/tmp/screen.jpg", Some("image/jpeg"))],
                input: json!({"prepared": true}),
            };
            first.id = "inbox_1".into();
            let second = Queued {
                id: "inbox_2".into(),
                created_ms: 200,
                delivery: Delivery::Steer,
                text: "send next".into(),
                files: Vec::new(),
                input: json!({"prepared": 2}),
            };
            inbox.push("ses-1", first).unwrap();
            inbox.push("ses-1", second).unwrap();
            save_serialized_inbox(
                &db,
                "antigravity",
                "ses-1",
                inbox.serialized_thread("ses-1"),
            )
            .await;
        }

        let db = SqliteStore::open(&db_path, None, &[MIGRATION]).unwrap();
        let loaded = load_agent_inboxes::<Value>(&db, "antigravity").await;
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].0, "ses-1");
        assert_eq!(loaded[0].1.len(), 2);
        assert_eq!(loaded[0].1[0].text, "first queued prompt");
        assert_eq!(loaded[0].1[0].delivery, Delivery::Queue);
        assert_eq!(loaded[0].1[0].files.len(), 1);
        assert_eq!(loaded[0].1[1].text, "send next");
        assert_eq!(loaded[0].1[1].delivery, Delivery::Steer);

        save_serialized_inbox(&db, "antigravity", "ses-1", None).await;
        assert!(load_agent_inboxes::<Value>(&db, "antigravity")
            .await
            .is_empty());
    }
}
