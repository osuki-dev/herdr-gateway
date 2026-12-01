//! Reader-owned history boundaries. Tokens name rows, never advance a reader
//! implicitly, and are scoped to one session incarnation on this Gateway.
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};

use super::{MemoryMirror, SessionState};
use crate::agents::{
    domain::{
        count_visible_blocks, slice_wire_bytes, take_newest_blocks, AgentSessionId, TimelineItem,
    },
    ports::{agent::AgentError, mirror::AgentSessionSnapshot},
};

/// Default visible timeline blocks served by `GET .../timeline/window`.
pub(crate) const WINDOW_ROWS: usize = 100;
/// Maximum `limit` (visible blocks) accepted by `GET .../timeline/window`.
pub(crate) const MAX_WINDOW_LIMIT: usize = 500;
/// Hard ceiling on raw `TimelineItem`s returned in one initial window so a
/// multi-thousand-call tool loop stays strictly bounded on the wire.
pub(crate) const MAX_WINDOW_RAW_ROWS: usize = 800;
/// Target visible timeline blocks served per `POST .../timeline/page`.
pub(crate) const PAGE_ROWS: usize = 80;
/// Hard ceiling on raw `TimelineItem`s returned in one older history page.
pub(crate) const MAX_PAGE_RAW_ROWS: usize = 600;

#[derive(Serialize)]
pub(crate) struct HistoryWindow {
    #[serde(flatten)]
    pub snapshot: AgentSessionSnapshot,
    pub history_cursor: Option<String>,
    #[serde(skip)]
    pub unchanged: bool,
    /// Omit `history_cursor` from JSON when serving an uninitialized preview tail
    /// so clients do not mistake a partial cold preview for an exhausted history.
    #[serde(skip)]
    pub omit_cursor: bool,
}

#[derive(Serialize)]
pub(crate) struct HistoryPage {
    pub items: Vec<TimelineItem>,
    pub history_cursor: Option<String>,
    pub exhausted: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    session: String,
    epoch: String,
    generation: u64,
    anchor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    snapshot_revision: Option<u64>,
}

impl SessionState {
    fn cursor(&self, item: &TimelineItem) -> String {
        self.encode_cursor(item, None)
    }

    fn encode_cursor(&self, item: &TimelineItem, snapshot_revision: Option<u64>) -> String {
        let cursor = Cursor {
            session: self.info.asid.0.clone(),
            epoch: self.history_epoch.clone(),
            generation: self.history_removal_generation,
            anchor: item.id.clone(),
            snapshot_revision,
        };
        // This concrete struct contains only strings and an integer.
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&cursor).expect("history cursor is serializable"))
    }

    fn decode_cursor(&self, encoded: &str) -> Result<Cursor, AgentError> {
        if encoded.len() > 4096 {
            return Err(AgentError::HistoryCursorLost);
        }
        let cursor: Cursor = URL_SAFE_NO_PAD
            .decode(encoded)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .ok_or(AgentError::HistoryCursorLost)?;
        if cursor.session != self.info.asid.0
            || cursor.epoch != self.history_epoch
            || cursor.generation != self.history_removal_generation
        {
            return Err(AgentError::HistoryCursorLost);
        }
        Ok(cursor)
    }

    fn anchor(&self, cursor: &Cursor) -> Result<&TimelineItem, AgentError> {
        self.timeline
            .get(&cursor.anchor)
            .or_else(|| {
                self.history_frontier
                    .as_ref()
                    .filter(|row| row.id == cursor.anchor)
            })
            .ok_or(AgentError::HistoryCursorLost)
    }
}

impl MemoryMirror {
    pub(crate) async fn history_window(
        &self,
        asid: &AgentSessionId,
        cursor: Option<&str>,
        limit: usize,
        if_seq: Option<u64>,
    ) -> Result<HistoryWindow, AgentError> {
        let sessions = self.sessions.read().await;
        let state = sessions.get(asid).ok_or(AgentError::HistoryCursorLost)?;
        let decoded = cursor.map(|value| state.decode_cursor(value)).transpose()?;
        // Older-page backfills may change rows without a public event sequence.
        let unchanged = if_seq == Some(state.current_seq)
            && decoded.as_ref().and_then(|c| c.snapshot_revision) == Some(state.snapshot_state_seq);
        let rows: Vec<_> = match decoded.as_ref() {
            Some(cursor) => {
                let anchor = state.anchor(cursor)?;
                // A retained frontier permits paging, but cannot reconstruct a
                // resync whose rows have already left the cache.
                if !state.timeline.contains_key(&anchor.id) {
                    return Err(AgentError::HistoryCursorLost);
                }
                if unchanged {
                    Vec::new()
                } else {
                    state.timeline.from(anchor).collect()
                }
            }
            None => take_newest_blocks(state.timeline.ordered().rev(), limit, MAX_WINDOW_RAW_ROWS),
        };
        Ok(HistoryWindow {
            unchanged,
            omit_cursor: false,
            history_cursor: if unchanged {
                cursor.map(str::to_owned)
            } else {
                rows.first()
                    .map(|row| state.encode_cursor(row, Some(state.snapshot_state_seq)))
            },
            snapshot: AgentSessionSnapshot {
                info: state.info.clone(),
                timeline: rows.iter().map(|row| (*row).clone()).collect(),
                permissions: state.permissions.values().cloned().collect(),
                forms: state.forms.values().cloned().collect(),
                inbox: state.inbox.clone(),
                seq: state.current_seq,
            },
        })
    }

    /// The caller holds the session history gate through the provider read.
    pub(crate) async fn history_boundary(
        &self,
        asid: &AgentSessionId,
        cursor: &str,
    ) -> Result<TimelineItem, AgentError> {
        let sessions = self.sessions.read().await;
        let state = sessions.get(asid).ok_or(AgentError::HistoryCursorLost)?;
        Ok(state.anchor(&state.decode_cursor(cursor)?)?.clone())
    }

    /// A provider may backfill a newly discovered row on either side of the
    /// reader boundary (for example when Codex establishes canonical ordering).
    /// Return every mapped source row: filtering it by the old boundary would
    /// permanently hide it on the first traversal. Only the cursor moves back.
    pub(crate) async fn fetched_history_page(
        &self,
        asid: &AgentSessionId,
        cursor: &str,
        boundary: &TimelineItem,
        mut items: Vec<TimelineItem>,
        exhausted: bool,
    ) -> Result<HistoryPage, AgentError> {
        let sessions = self.sessions.read().await;
        let state = sessions.get(asid).ok_or(AgentError::HistoryCursorLost)?;
        if state.decode_cursor(cursor)?.anchor != boundary.id {
            return Err(AgentError::HistoryCursorLost);
        }
        let boundary = state.timeline.get(&boundary.id).unwrap_or(boundary);
        items.sort_unstable_by(|a, b| a.sort_key().cmp(&b.sort_key()));
        let next = items
            .iter()
            .find(|row| row.sort_key() < boundary.sort_key())
            .map(|row| state.cursor(row))
            .unwrap_or_else(|| cursor.to_owned());
        Ok(HistoryPage {
            history_cursor: Some(next),
            exhausted: exhausted && items.is_empty(),
            items,
        })
    }

    /// Only clone rows being returned. `fetched` also covers provider pages
    /// older than the bounded mirror: a single reader can page beyond its cap.
    pub(crate) async fn history_page(
        &self,
        asid: &AgentSessionId,
        cursor: &str,
        boundary: &TimelineItem,
        fetched: &[TimelineItem],
        exhausted: bool,
    ) -> Result<HistoryPage, AgentError> {
        let sessions = self.sessions.read().await;
        let state = sessions.get(asid).ok_or(AgentError::HistoryCursorLost)?;
        // A fetch can advance the retained frontier. Check the epoch/removal
        // boundary against a token for the old row without requiring retention.
        if state.decode_cursor(cursor)?.anchor != boundary.id {
            return Err(AgentError::HistoryCursorLost);
        }
        let boundary = state.timeline.get(&boundary.id).unwrap_or(boundary);
        let mut rows = take_newest_blocks(
            state.timeline.before(boundary).rev(),
            PAGE_ROWS,
            MAX_PAGE_RAW_ROWS,
        );
        if !fetched.is_empty() {
            rows.extend(fetched.iter().filter(|row| {
                !state.timeline.contains_key(&row.id) && row.sort_key() < boundary.sort_key()
            }));
            // Only the bounded page and any uncached provider rows participate.
            rows.sort_unstable_by_key(|row| row.sort_key());
            rows = take_newest_blocks(rows.iter().copied().rev(), PAGE_ROWS, MAX_PAGE_RAW_ROWS);
        }
        Ok(HistoryPage {
            history_cursor: rows
                .first()
                .map(|row| state.cursor(row))
                .or_else(|| Some(cursor.to_owned())),
            exhausted: exhausted && rows.is_empty(),
            items: rows.iter().map(|row| (*row).clone()).collect(),
        })
    }

    /// `(raw_items, visible_blocks, total_wire_bytes)` diagnostics so
    /// `SessionService` can detect when a raw provider batch collapsed into a
    /// handful of folded tool-call rows and fetch another bounded chunk.
    pub(crate) async fn retained_density(
        &self,
        asid: &AgentSessionId,
    ) -> Option<(usize, usize, usize)> {
        let sessions = self.sessions.read().await;
        let state = sessions.get(asid)?;
        let raw_len = state.timeline.len();
        let visible = count_visible_blocks(state.timeline.ordered());
        let bytes = slice_wire_bytes(state.timeline.ordered());
        Some((raw_len, visible, bytes))
    }

    /// Whether `cursor`'s oldest page item already sits at the very start of
    /// retained mirror history (meaning no older cached rows remain above it).
    pub(crate) async fn page_reaches_oldest_retained(
        &self,
        asid: &AgentSessionId,
        oldest_page_item_id: &str,
    ) -> bool {
        let sessions = self.sessions.read().await;
        let Some(state) = sessions.get(asid) else {
            return true;
        };
        let reached = state
            .timeline
            .ordered()
            .next()
            .is_none_or(|first| first.id == oldest_page_item_id);
        reached
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::domain::{AgentPart, TimelineRole};
    use crate::agents::ports::mirror::SessionMirrorPort;
    use std::collections::HashSet;

    fn row(n: usize) -> TimelineItem {
        TimelineItem {
            id: format!("item-{n:06}"),
            message_id: format!("message-{n:06}"),
            role: TimelineRole::Assistant,
            part: AgentPart::Text {
                text: "message".repeat(100),
            },
            seq: 0,
            updated_ms: 1,
            ordinal: 0,
            attachments: None,
            image_assets: None,
            generation: None,
            origin: None,
        }
    }

    async fn fixture(count: usize) -> (MemoryMirror, AgentSessionId) {
        let mirror = MemoryMirror::for_agent("codex");
        let id = AgentSessionId("session".into());
        mirror
            .update_session(crate::test_support::fake_session("session", 1))
            .await;
        mirror
            .upsert_timeline_items(&id, (0..count).map(row).collect())
            .await;
        mirror.mark_history_initialized(&id).await;
        (mirror, id)
    }

    #[tokio::test]
    async fn warm_entry_and_independent_readers_page_without_gaps_or_duplicates() {
        let (mirror, id) = fixture(1683).await;
        let entry = mirror
            .history_window(&id, None, WINDOW_ROWS, None)
            .await
            .unwrap();
        assert_eq!(entry.snapshot.timeline.len(), 100);
        assert_eq!(entry.snapshot.timeline[0].id, row(1583).id);
        let first_cursor = entry.history_cursor.unwrap();
        let mut cursor = first_cursor.clone();
        let mut seen: HashSet<_> = entry
            .snapshot
            .timeline
            .iter()
            .map(|r| r.id.clone())
            .collect();
        loop {
            let boundary = mirror.history_boundary(&id, &cursor).await.unwrap();
            let page = mirror
                .history_page(&id, &cursor, &boundary, &[], false)
                .await
                .unwrap();
            if page.items.is_empty() {
                break;
            }
            for item in &page.items {
                assert!(seen.insert(item.id.clone()), "duplicate row");
            }
            cursor = page.history_cursor.unwrap();
        }
        assert_eq!(seen.len(), 1683);
        // Repeating a request or a second reader's first pull does not consume it.
        let boundary = mirror.history_boundary(&id, &first_cursor).await.unwrap();
        let second = mirror
            .history_page(&id, &first_cursor, &boundary, &[], false)
            .await
            .unwrap();
        assert_eq!(second.items.len(), 80);
        assert_eq!(second.items[0].id, row(1503).id);
        mirror.upsert_timeline_items(&id, vec![row(1683)]).await;
        let resync = mirror
            .history_window(&id, second.history_cursor.as_deref(), WINDOW_ROWS, None)
            .await
            .unwrap();
        assert_eq!(resync.snapshot.timeline.first().unwrap().id, row(1503).id);
        assert_eq!(resync.snapshot.timeline.last().unwrap().id, row(1683).id);
        assert_eq!(
            mirror
                .history_window(&id, None, WINDOW_ROWS, None)
                .await
                .unwrap()
                .snapshot
                .timeline
                .len(),
            100
        );
    }

    #[tokio::test]
    async fn cursors_reject_cross_session_gateway_recreation_removal_and_malformed_input() {
        let (mirror, id) = fixture(200).await;
        let cursor = mirror
            .history_window(&id, None, WINDOW_ROWS, None)
            .await
            .unwrap()
            .history_cursor
            .unwrap();
        let (other_gateway, other_id) = fixture(200).await;
        assert!(other_gateway
            .history_boundary(&other_id, &cursor)
            .await
            .is_err());
        let other = AgentSessionId("other".into());
        mirror
            .update_session(crate::test_support::fake_session("other", 1))
            .await;
        assert!(mirror.history_boundary(&other, &cursor).await.is_err());
        for invalid in ["invalid", &"a".repeat(5000)] {
            assert!(mirror.history_boundary(&id, invalid).await.is_err());
        }
        mirror
            .sessions
            .write()
            .await
            .get_mut(&id)
            .unwrap()
            .history_removal_generation += 1;
        assert!(mirror.history_boundary(&id, &cursor).await.is_err());
        mirror.sessions.write().await.remove(&id);
        mirror
            .update_session(crate::test_support::fake_session("session", 1))
            .await;
        assert!(mirror.history_boundary(&id, &cursor).await.is_err());
    }

    #[tokio::test]
    async fn older_pages_do_not_become_live_output_and_can_continue_past_cache_capacity() {
        let mirror = MemoryMirror::for_agent("codex");
        let id = AgentSessionId("session".into());
        mirror
            .update_session(crate::test_support::fake_session("session", 1))
            .await;
        mirror
            .upsert_timeline_items(&id, (200..5200).map(row).collect())
            .await;
        let cursor = {
            let sessions = mirror.sessions.read().await;
            let state = sessions.get(&id).unwrap();
            state.cursor(&row(200))
        };
        let gate = mirror.history_gate(&id).await;
        let _read = gate.lock().await;
        let revision = mirror.history_read_revision(&id).await.unwrap();
        let boundary = mirror.history_boundary(&id, &cursor).await.unwrap();
        let fetched = mirror
            .accept_earlier_window_history(
                &id,
                &gate,
                revision,
                (120..200).map(row).collect(),
                None,
            )
            .await
            .unwrap();
        let page = mirror
            .history_page(&id, &cursor, &boundary, &fetched, false)
            .await
            .unwrap();
        assert_eq!(page.items.len(), 80);
        assert_eq!(page.items[0].id, row(120).id);
        assert!(mirror
            .get_events_after(&id, revision.0)
            .await
            .unwrap()
            .is_empty());
        let delta = mirror.get_timeline_delta(&id, revision.0).await;
        assert!(delta.0.is_empty());
        let cursor = page.history_cursor.unwrap();
        let boundary = mirror.history_boundary(&id, &cursor).await.unwrap();
        let revision = mirror.history_read_revision(&id).await.unwrap();
        let fetched = mirror
            .accept_earlier_window_history(&id, &gate, revision, (40..120).map(row).collect(), None)
            .await
            .unwrap();
        let page = mirror
            .history_page(&id, &cursor, &boundary, &fetched, false)
            .await
            .unwrap();
        assert_eq!(page.items[0].id, row(40).id);
        assert_eq!(page.items.len(), 80);
        // An evicted older boundary must fail explicitly, never skip to the
        // shared provider cursor another reader has already advanced.
        assert!(mirror.history_boundary(&id, &cursor).await.is_err());
    }
    #[tokio::test]
    async fn provider_backfill_after_the_boundary_is_not_lost_on_first_traversal() {
        let (mirror, id) = fixture(200).await;
        let entry = mirror
            .history_window(&id, None, WINDOW_ROWS, None)
            .await
            .unwrap();
        let cursor = entry.history_cursor.unwrap();
        let boundary = mirror.history_boundary(&id, &cursor).await.unwrap();
        let mut discovered = row(150);
        discovered.id = "newly-discovered-canonical-row".into();
        let gate = mirror.history_gate(&id).await;
        let revision = mirror.history_read_revision(&id).await.unwrap();
        mirror
            .accept_earlier_window_history(&id, &gate, revision, vec![discovered.clone()], None)
            .await
            .unwrap();
        let caught_up = mirror
            .history_window(&id, Some(&cursor), 40, Some(entry.snapshot.seq))
            .await
            .unwrap();
        assert_eq!(caught_up.snapshot.seq, entry.snapshot.seq);
        assert!(!caught_up.unchanged);
        assert!(caught_up
            .snapshot
            .timeline
            .iter()
            .any(|r| r.id == discovered.id));
        let page = mirror
            .fetched_history_page(
                &id,
                &cursor,
                &boundary,
                vec![discovered.clone(), row(20)],
                false,
            )
            .await
            .unwrap();
        assert_eq!(
            page.items.iter().map(|row| &row.id).collect::<Vec<_>>(),
            vec![&row(20).id, &discovered.id]
        );
        assert_ne!(page.history_cursor.as_ref().unwrap(), &cursor);
        let page = mirror
            .fetched_history_page(&id, &cursor, &boundary, vec![discovered], false)
            .await
            .unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.history_cursor.as_deref(), Some(cursor.as_str()));
        assert!(!page.exhausted);
    }
    #[tokio::test]
    async fn refresh_merges_newest_rows_and_rebases_retained_history_without_losing_reader_boundaries(
    ) {
        use crate::agents::ports::agent::HistoryCommit;
        let (mirror, id) = fixture(1000).await;
        let initial = mirror
            .history_window(&id, None, WINDOW_ROWS, None)
            .await
            .unwrap();
        let revision = mirror.snapshot_read_revision(&id).await;
        let mut fresh = row(950);
        fresh.part = AgentPart::Text {
            text: "refreshed".into(),
        };
        fresh.message_id = "canonical-newest".into();
        let snapshot = AgentSessionSnapshot {
            info: initial.snapshot.info.clone(),
            timeline: vec![fresh.clone()],
            permissions: vec![],
            forms: vec![],
            inbox: vec![],
            seq: 0,
        };
        let commit = HistoryCommit {
            order: [
                (row(10).message_id, "message-000011-before".into()),
                (fresh.message_id.clone(), "must-not-rebase-fresh".into()),
            ]
            .into(),
            fresh_ids: [fresh.id.clone()].into(),
            ..Default::default()
        };
        mirror
            .refresh_prepared_history(snapshot.clone(), revision, Some(Box::new(|| Ok(commit))))
            .await
            .unwrap()
            .unwrap();
        let all = mirror.get_snapshot(&id).await.unwrap();
        assert_eq!(all.timeline.len(), 1000);
        assert_eq!(
            all.timeline
                .iter()
                .find(|item| item.id == row(10).id)
                .unwrap()
                .message_id,
            "message-000011-before"
        );
        assert_eq!(
            all.timeline
                .iter()
                .find(|item| item.id == fresh.id)
                .unwrap(),
            &fresh
        );
        let resynced = mirror
            .history_window(&id, initial.history_cursor.as_deref(), WINDOW_ROWS, None)
            .await
            .unwrap();
        assert!(resynced
            .snapshot
            .timeline
            .iter()
            .any(|item| item.id == row(900).id));
        assert!(all
            .timeline
            .windows(2)
            .all(|pair| pair[0].sort_key() < pair[1].sort_key()));
        assert!(mirror
            .get_events_after(&id, initial.snapshot.seq)
            .await
            .is_none());
        assert!(mirror
            .get_events_after(&id, all.seq)
            .await
            .unwrap()
            .is_empty());

        // A stale read and a refused provider commit must not change either
        // retained history or the ordered index.
        let revision = mirror.snapshot_read_revision(&id).await;
        mirror
            .update_status(&id, crate::agents::domain::AgentSessionStatus::Busy, None)
            .await;
        assert!(mirror
            .refresh_prepared_history(
                snapshot.clone(),
                revision,
                Some(Box::new(|| panic!("stale read committed")))
            )
            .await
            .unwrap()
            .is_none());
        let revision = mirror.snapshot_read_revision(&id).await;
        assert!(mirror
            .refresh_prepared_history(
                snapshot,
                revision,
                Some(Box::new(|| Err(AgentError::HistoryCursorLost)))
            )
            .await
            .is_err());
        assert_eq!(
            mirror.get_snapshot(&id).await.unwrap().timeline,
            all.timeline
        );
    }

    #[tokio::test]
    async fn folded_activity_runs_preserve_full_turns_across_window_and_pages() {
        use crate::agents::domain::{ToolCall, ToolCallStatus, ToolTime};
        use serde_json::json;

        let mirror = MemoryMirror::for_agent("antigravity");
        let id = AgentSessionId("tool-heavy-session".into());
        mirror
            .update_session(crate::test_support::fake_session("tool-heavy-session", 1))
            .await;

        let mut items = Vec::new();
        let mut idx = 0usize;
        // 35 completed turns (each: user prompt + 10 tool/reasoning rows + assistant reply = 3 blocks)
        // followed by 1 active turn (user prompt + 41 tool calls + 15 reasoning rows = 2 blocks).
        // Total visible blocks = 35 * 3 + 2 = 107 blocks (647 raw items).
        for turn in 0..35 {
            items.push(TimelineItem {
                id: format!("item-{idx:06}"),
                message_id: format!("msg-{idx:06}"),
                role: TimelineRole::User,
                part: AgentPart::Text {
                    text: format!("user prompt {turn}"),
                },
                seq: 0,
                updated_ms: 1,
                ordinal: 0,
                attachments: None,
                image_assets: None,
                generation: None,
                origin: None,
            });
            idx += 1;
            for step in 0..10 {
                let part = if step % 3 == 0 {
                    AgentPart::Reasoning {
                        text: "thinking".into(),
                        duration_ms: None,
                    }
                } else {
                    AgentPart::Tool(ToolCall {
                        id: format!("call-{idx}"),
                        name: "edit_file".into(),
                        title: None,
                        input: json!({}),
                        output: None,
                        content: None,
                        metadata: None,
                        state: ToolCallStatus::Completed,
                        status: ToolCallStatus::Completed,
                        error: None,
                        child_session_id: None,
                        background: false,
                        input_partial: None,
                        truncated: false,
                        time: ToolTime::default(),
                    })
                };
                items.push(TimelineItem {
                    id: format!("item-{idx:06}"),
                    message_id: format!("msg-{idx:06}"),
                    role: TimelineRole::Assistant,
                    part,
                    seq: 0,
                    updated_ms: 1,
                    ordinal: 0,
                    attachments: None,
                    image_assets: None,
                    generation: None,
                    origin: None,
                });
                idx += 1;
            }
            items.push(TimelineItem {
                id: format!("item-{idx:06}"),
                message_id: format!("msg-{idx:06}"),
                role: TimelineRole::Assistant,
                part: AgentPart::Text {
                    text: format!("assistant reply {turn}"),
                },
                seq: 0,
                updated_ms: 1,
                ordinal: 0,
                attachments: None,
                image_assets: None,
                generation: None,
                origin: None,
            });
            idx += 1;
        }

        // Active final turn with 41 tool calls + 15 reasoning items (56 activity items):
        items.push(TimelineItem {
            id: format!("item-{idx:06}"),
            message_id: format!("msg-{idx:06}"),
            role: TimelineRole::User,
            part: AgentPart::Text {
                text: "Fixing UI Styles And Worktree".into(),
            },
            seq: 0,
            updated_ms: 1,
            ordinal: 0,
            attachments: None,
            image_assets: None,
            generation: None,
            origin: None,
        });
        idx += 1;
        for step in 0..56 {
            let part = if step < 15 {
                AgentPart::Reasoning {
                    text: "thinking".into(),
                    duration_ms: None,
                }
            } else {
                AgentPart::Tool(ToolCall {
                    id: format!("call-{idx}"),
                    name: "edit".into(),
                    title: None,
                    input: json!({}),
                    output: None,
                    content: None,
                    metadata: None,
                    state: ToolCallStatus::Completed,
                    status: ToolCallStatus::Completed,
                    error: None,
                    child_session_id: None,
                    background: false,
                    input_partial: None,
                    truncated: false,
                    time: ToolTime::default(),
                })
            };
            items.push(TimelineItem {
                id: format!("item-{idx:06}"),
                message_id: format!("msg-{idx:06}"),
                role: TimelineRole::Assistant,
                part,
                seq: 0,
                updated_ms: 1,
                ordinal: 0,
                attachments: None,
                image_assets: None,
                generation: None,
                origin: None,
            });
            idx += 1;
        }
        let total_raw = items.len();
        mirror.upsert_timeline_items(&id, items).await;
        mirror.mark_history_initialized(&id).await;

        // App requests limit=40: must receive 40 visible blocks (well over 40 raw rows),
        // including the active turn's user prompt AND multiple preceding turns!
        let entry = mirror.history_window(&id, None, 40, None).await.unwrap();
        assert_eq!(count_visible_blocks(&entry.snapshot.timeline), 40);
        assert!(entry.snapshot.timeline.len() > 150);
        assert!(entry.snapshot.timeline.iter().any(|row| {
            matches!(&row.part, AgentPart::Text { text } if text == "Fixing UI Styles And Worktree")
        }));

        // Page all the way to the beginning with zero gaps and zero duplicates.
        let mut seen: HashSet<_> = entry
            .snapshot
            .timeline
            .iter()
            .map(|r| r.id.clone())
            .collect();
        let mut cursor = entry.history_cursor.unwrap();
        loop {
            let boundary = mirror.history_boundary(&id, &cursor).await.unwrap();
            let page = mirror
                .history_page(&id, &cursor, &boundary, &[], false)
                .await
                .unwrap();
            if page.items.is_empty() {
                break;
            }
            for item in &page.items {
                assert!(seen.insert(item.id.clone()), "duplicate row {}", item.id);
            }
            cursor = page.history_cursor.unwrap();
        }
        assert_eq!(seen.len(), total_raw);
    }

    #[tokio::test]
    async fn acp_native_reload_truncates_outputs_and_keeps_pages_within_ws_budget() {
        use crate::agents::domain::{ToolCall, ToolCallStatus, ToolTime, HARD_MAX_SLICE_BYTES};
        use serde_json::json;

        let mirror = MemoryMirror::for_agent("antigravity");
        let id = AgentSessionId("acp-session".into());
        let info = crate::test_support::fake_session("acp-session", 1);
        let revision = mirror.native_reload_revision(&id).await;

        let mut timeline = Vec::new();
        let huge_output = "o".repeat(180 * 1024);
        let large_input = "i".repeat(32 * 1024);
        timeline.push(TimelineItem {
            id: "item-000000".into(),
            message_id: "msg-000000".into(),
            role: TimelineRole::User,
            part: AgentPart::Text {
                text: "oldest prompt".into(),
            },
            seq: 0,
            updated_ms: 1,
            ordinal: 0,
            attachments: None,
            image_assets: None,
            generation: None,
            origin: None,
        });
        for i in 1..=150 {
            timeline.push(TimelineItem {
                id: format!("item-{i:06}"),
                message_id: format!("msg-{i:06}"),
                role: TimelineRole::Assistant,
                part: AgentPart::Tool(ToolCall {
                    id: format!("call-{i}"),
                    name: "run_command".into(),
                    title: Some("Run tests".into()),
                    input: json!({ "CommandLine": large_input }),
                    output: Some(json!(huge_output)),
                    content: Some(json!([{ "type": "text", "text": huge_output }])),
                    metadata: None,
                    state: ToolCallStatus::Completed,
                    status: ToolCallStatus::Completed,
                    error: None,
                    child_session_id: None,
                    background: false,
                    input_partial: None,
                    truncated: false,
                    time: ToolTime::default(),
                }),
                seq: 0,
                updated_ms: 1,
                ordinal: 0,
                attachments: None,
                image_assets: None,
                generation: None,
                origin: None,
            });
        }
        for i in 151..=180 {
            timeline.push(row(i));
        }
        let total = timeline.len();
        let accepted = mirror
            .replace_native_snapshot(
                AgentSessionSnapshot {
                    info,
                    timeline,
                    permissions: Vec::new(),
                    forms: Vec::new(),
                    inbox: Vec::new(),
                    seq: 0,
                },
                revision,
            )
            .await
            .unwrap();
        assert!(accepted);

        let entry = mirror.history_window(&id, None, 25, None).await.unwrap();
        assert!(serde_json::to_string(&entry).unwrap().len() <= HARD_MAX_SLICE_BYTES + 64 * 1024);

        let mut seen: HashSet<_> = entry
            .snapshot
            .timeline
            .iter()
            .map(|r| r.id.clone())
            .collect();
        let mut cursor = entry.history_cursor.unwrap();
        loop {
            let boundary = mirror.history_boundary(&id, &cursor).await.unwrap();
            let page = mirror
                .history_page(&id, &cursor, &boundary, &[], true)
                .await
                .unwrap();
            let wire_len = serde_json::to_string(&page).unwrap().len();
            assert!(
                wire_len <= HARD_MAX_SLICE_BYTES + 128 * 1024,
                "page wire_len={wire_len} must stay well below the 16 MiB WebSocket budget"
            );
            if page.items.is_empty() {
                assert!(page.exhausted);
                break;
            }
            for item in &page.items {
                if let AgentPart::Tool(ref call) = item.part {
                    assert!(
                        call.truncated,
                        "replace_native_snapshot must truncate oversized tool output"
                    );
                    assert!(call.content.is_none());
                }
                assert!(seen.insert(item.id.clone()));
            }
            cursor = page.history_cursor.unwrap();
        }
        assert_eq!(seen.len(), total);
    }
}
