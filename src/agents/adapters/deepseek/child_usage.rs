//! What a session's subagents spent, rolled into its total.
//!
//! DeepSeek Harness runs a subagent as a session of its own whose header
//! says `origin: "subagent"` and names the spawning session in
//! `parentSession`; `session/list` carries both (`origin`,
//! `parentSessionId`), and a session's `tokenUsage` folds only its own
//! model calls. A fork also names its source in `parentSession` but has no
//! `origin`, so it is never counted. A child gone from the list, or listed
//! without a `tokenUsage` hint, keeps the share last read for it
//! (`agents::child_usage`).

use std::collections::HashMap;

use serde_json::Value;

use crate::agents::child_usage::{self, Live, MAX_CHILDREN};
use crate::agents::domain::{AgentSessionInfo, TokensUsage};

/// Subagent levels followed below a session.
const MAX_DEPTH: usize = 8;

/// Each of `ids`' subagents in `list` (`session/list` items), transitively,
/// with what each spent, for those whose spend is listed.
pub(super) fn spawned_in(list: &[Value], ids: &[String]) -> Live {
    let mut children: HashMap<&str, Vec<(&str, Option<TokensUsage>)>> = HashMap::new();
    for item in list {
        let (Some(id), Some(parent)) = (
            item.get("sessionId").and_then(Value::as_str),
            item.get("parentSessionId").and_then(Value::as_str),
        ) else {
            continue;
        };
        if item.get("origin").and_then(Value::as_str) != Some("subagent") {
            continue;
        }
        let spent = super::mapper::map_session(item).and_then(|info| info.tokens);
        children.entry(parent).or_default().push((id, spent));
    }
    let mut live = Live::new();
    for root in ids {
        let mut seen = std::collections::HashSet::new();
        let mut level = vec![root.as_str()];
        let mut counted = Vec::new();
        for _ in 0..MAX_DEPTH {
            let mut next = Vec::new();
            for parent in level {
                for (child, spent) in children.get(parent).into_iter().flatten() {
                    if seen.len() < MAX_CHILDREN && *child != root && seen.insert(*child) {
                        next.push(*child);
                        if let Some(spent) = spent {
                            counted.push(((*child).to_owned(), spent.clone()));
                        }
                    }
                }
            }
            if next.is_empty() {
                break;
            }
            level = next;
        }
        if !counted.is_empty() {
            live.insert(root.clone(), counted);
        }
    }
    live
}

/// Add each session's subagents, as `list` has them, to its own totals.
pub(crate) async fn roll_up(list: &[Value], sessions: &mut [AgentSessionInfo]) {
    let ids: Vec<String> = sessions.iter().map(|info| info.asid.0.clone()).collect();
    let live = spawned_in(list, &ids);
    let children = child_usage::totals(super::KIND, ids, live).await;
    for info in sessions {
        if let Some(children) = children.get(&info.asid.0) {
            let own = info.tokens.clone().unwrap_or_default();
            info.tokens = Some(own.with_subagents(children));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// `session/list` as DeepSeek Harness answers it: a session, the
    /// subagent it spawned and that one's own, a fork of the session, and
    /// a subagent listed without its spend.
    #[test]
    fn a_session_counts_its_subagents_transitively_never_a_fork() {
        let item = |id: &str, parent: Option<&str>, origin: Option<&str>, spent: Option<u64>| {
            let mut item = json!({"sessionId": id, "updatedAt": 1, "running": false});
            if let Some(parent) = parent {
                item["parentSessionId"] = json!(parent);
            }
            if let Some(origin) = origin {
                item["origin"] = json!(origin);
            }
            if let Some(input) = spent {
                item["projections"] = json!({"kind": "cached", "asOfSeq": 1, "values": {
                    "tokenUsage": {"uncachedInputTokens": input, "outputTokens": 1,
                        "cacheReadTokens": 0, "cacheWriteTokens": 0}}});
            }
            item
        };
        let list = [
            item("root", None, None, Some(1000)),
            item("worker", Some("root"), Some("subagent"), Some(20)),
            item("nested", Some("worker"), Some("subagent"), Some(3)),
            item("fork", Some("root"), None, Some(7000)),
            item("quiet", Some("root"), Some("subagent"), None),
        ];
        let live = spawned_in(&list, &["root".into(), "fork".into(), "nested".into()]);
        let mut root: Vec<_> = live["root"]
            .iter()
            .map(|(id, spent)| (id.as_str(), spent.input, spent.output))
            .collect();
        root.sort();
        assert_eq!(root, [("nested", 3, 1), ("worker", 20, 1)]);
        assert!(!live.contains_key("fork") && !live.contains_key("nested"));
    }
}
