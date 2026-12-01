use std::sync::Arc;

use crate::agents::domain::{
    AgentCatalog, AgentSessionId, AgentSessionInfo, ModelRef, SessionPage, SessionQuery,
};
use crate::agents::ports::agent::{AgentError, AgentPort, FileDiffItem};
use crate::agents::ports::mirror::{AgentSessionSnapshot, SessionMirrorPort};

/// Newest timeline items a snapshot / refresh opens with. Older pages come
/// from [`Self::load_earlier_timeline`] (scroll-to-top or "Load earlier").
/// Shared by every client: the desktop shows fewer rows on open by trimming
/// client-side, not by shrinking what the gateway reads.
const INITIAL_TIMELINE_LIMIT: usize = 100;
/// Items per older-history provider read batch.
const EARLIER_TIMELINE_LIMIT: usize = 80;
/// Minimum visible blocks (messages + folded activity groups) a window or page
/// aims to expose when a long tool-call run compresses raw items into 1-2 rows.
const MIN_VISIBLE_PAGE_BLOCKS: usize = 12;

fn is_activity_compressed(raw_len: usize, visible_blocks: usize, target_blocks: usize) -> bool {
    visible_blocks < target_blocks.min(MIN_VISIBLE_PAGE_BLOCKS)
        && raw_len > visible_blocks.saturating_add(10)
}

pub struct SessionService {
    agent: Arc<dyn AgentPort>,
    mirror: Arc<dyn SessionMirrorPort>,
    /// The concrete mirror, for the few operations that are not part of the
    /// port because nothing else implements them.
    memory: Option<Arc<crate::agents::adapters::memory_mirror::MemoryMirror>>,
    refresh_slots: tokio::sync::Semaphore,
}

impl SessionService {
    /// Read retained request identities only. Does not prepare or wake a provider.
    pub async fn pending_snapshots(&self) -> Vec<crate::agents::ports::AgentPendingSnapshot> {
        match &self.memory {
            Some(memory) => memory.pending_snapshots().await,
            None => Vec::new(),
        }
    }

    pub fn new(agent: Arc<dyn AgentPort>, mirror: Arc<dyn SessionMirrorPort>) -> Self {
        Self {
            agent,
            mirror,
            memory: None,
            refresh_slots: tokio::sync::Semaphore::new(4),
        }
    }

    /// Build a service that can also reach the in-memory mirror directly.
    pub fn with_memory_mirror(
        agent: Arc<dyn AgentPort>,
        mirror: Arc<crate::agents::adapters::memory_mirror::MemoryMirror>,
    ) -> Self {
        Self {
            agent,
            mirror: mirror.clone(),
            memory: Some(mirror),
            refresh_slots: tokio::sync::Semaphore::new(4),
        }
    }

    async fn mirror_pending(
        &self,
        asid: &AgentSessionId,
        permissions: Vec<crate::agents::domain::PermissionRequest>,
        forms: Vec<crate::agents::domain::FormRequest>,
    ) {
        if let Some(ref memory) = self.memory {
            memory.replace_pending(asid, permissions, forms).await;
        }
    }

    pub async fn list_sessions(
        &self,
        query: &SessionQuery,
    ) -> Result<Vec<AgentSessionInfo>, AgentError> {
        let mut sessions = self.agent.list_sessions(query).await?;
        self.overlay_sessions(&mut sessions).await;
        Ok(sessions)
    }

    pub async fn list_sessions_page(
        &self,
        query: &SessionQuery,
    ) -> Result<SessionPage, AgentError> {
        let mut page = self.agent.list_sessions_page(query).await?;
        self.overlay_sessions(&mut page.data).await;
        Ok(page)
    }

    async fn overlay_sessions(&self, sessions: &mut [AgentSessionInfo]) {
        for session in sessions {
            self.stamp(session);
            self.observe_runtime(session).await;
            if let Some(memory) = &self.memory {
                memory.overlay_read_markers(session).await;
            }
        }
    }

    async fn observe_runtime(&self, info: &mut AgentSessionInfo) {
        if let Ok(Some(runtime)) = self.agent.session_runtime(&info.asid.0).await {
            runtime.apply(info);
        }
    }

    /// Tag a session with the agent that owns it. The one place agent
    /// results gain `agent_id`; adapters and routes never set it.
    fn stamp(&self, info: &mut AgentSessionInfo) {
        info.agent_id = self.agent.kind().to_string();
    }

    /// One session as the agent reports it, tagged with its agent.
    pub async fn get_session(&self, asid: &str) -> Result<AgentSessionInfo, AgentError> {
        let mut info = self.agent.get_session(asid).await?;
        self.stamp(&mut info);
        self.observe_runtime(&mut info).await;
        if let Some(memory) = &self.memory {
            memory.overlay_read_markers(&mut info).await;
        }
        Ok(info)
    }

    pub async fn create_session(
        &self,
        directory: Option<&str>,
        model: Option<&ModelRef>,
        mode: Option<&str>,
    ) -> Result<AgentSessionInfo, AgentError> {
        self.create_session_with_auto_approve(directory, model, mode, false)
            .await
    }

    pub async fn create_session_with_auto_approve(
        &self,
        directory: Option<&str>,
        model: Option<&ModelRef>,
        mode: Option<&str>,
        auto_approve: bool,
    ) -> Result<AgentSessionInfo, AgentError> {
        let mut info = self
            .agent
            .create_session_with_auto_approve(directory, model, mode, auto_approve)
            .await?;
        self.stamp(&mut info);
        self.observe_runtime(&mut info).await;
        self.mirror.update_session(info.clone()).await;
        if let Some(memory) = &self.memory {
            memory.mark_history_initialized(&info.asid).await;
        }
        Ok(info)
    }

    /// [`Self::create_session_with_auto_approve`] with MCP servers of the
    /// session's own (`AgentPort::create_scoped_session`).
    pub async fn create_scoped_session(
        &self,
        directory: Option<&str>,
        model: Option<&ModelRef>,
        mode: Option<&str>,
        auto_approve: bool,
        mcp_servers: &serde_json::Value,
    ) -> Result<AgentSessionInfo, AgentError> {
        let mut info = self
            .agent
            .create_scoped_session(directory, model, mode, auto_approve, mcp_servers)
            .await?;
        self.stamp(&mut info);
        self.observe_runtime(&mut info).await;
        self.mirror.update_session(info.clone()).await;
        if let Some(memory) = &self.memory {
            memory.mark_history_initialized(&info.asid).await;
        }
        Ok(info)
    }

    pub async fn fork_session(
        &self,
        asid: &str,
        message_id: Option<&str>,
    ) -> Result<AgentSessionInfo, AgentError> {
        let mut info = self.agent.fork_session(asid, message_id).await?;
        if info.asid.0.is_empty() || info.asid.0 == asid {
            return Err(AgentError::Protocol(
                "Fork did not return a new session identity".into(),
            ));
        }
        self.stamp(&mut info);
        self.observe_runtime(&mut info).await;
        self.mirror.update_session(info.clone()).await;
        Ok(info)
    }

    /// An explicit foreground selection may restore a dormant native runtime.
    /// Ordinary reads and automatic history refreshes never carry this intent.
    pub async fn prepare_session(&self, asid: &AgentSessionId) -> Result<(), AgentError> {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let info = self.agent.get_session(&asid.0).await?;
            if info.asid != *asid {
                return Err(AgentError::Protocol(
                    "Session identity changed before preparation".into(),
                ));
            }
            self.agent.prepare_selected_session(&asid.0).await
        })
        .await
        .map_err(|_| {
            AgentError::NotAvailable(
                "Session preparation timed out; no prompt was submitted".into(),
            )
        })?
    }

    /// Read canonical history already retained by this service without waking
    /// the agent. Session metadata and live deltas alone are not a history read;
    /// callers must use `get_snapshot` when this returns `None`.
    pub async fn retained_snapshot(&self, asid: &AgentSessionId) -> Option<AgentSessionSnapshot> {
        let memory = self.memory.as_ref()?;
        if !memory.history_initialized(asid).await {
            return None;
        }
        let mut snapshot = self.mirror.get_snapshot(asid).await?;
        self.observe_runtime(&mut snapshot.info).await;
        Some(snapshot)
    }

    /// Fast read-only preview of recent messages from local native storage
    /// without waking the agent or marking the mirror initialized.
    pub async fn preview_snapshot(&self, asid: &AgentSessionId) -> Option<AgentSessionSnapshot> {
        let timeline = self
            .agent
            .preview_timeline(&asid.0, 100)
            .await
            .ok()
            .flatten()?;
        if timeline.is_empty() {
            return None;
        }
        let cached_info = match &self.memory {
            Some(memory) => memory.session_info(asid).await,
            None => None,
        };
        let mut info = match cached_info {
            Some(info) => info,
            None => self.agent.get_session(&asid.0).await.ok()?,
        };
        self.stamp(&mut info);
        self.observe_runtime(&mut info).await;
        Some(AgentSessionSnapshot {
            info,
            timeline,
            permissions: Vec::new(),
            forms: Vec::new(),
            inbox: Vec::new(),
            seq: 0,
        })
    }

    pub async fn get_snapshot(
        &self,
        asid: &AgentSessionId,
    ) -> Result<AgentSessionSnapshot, AgentError> {
        // Observing a retained snapshot is independent of foreground runtime
        // activation. A rejected observation leaves retained history untouched.
        self.agent.prepare_observed_session(&asid.0).await?;
        let history_gate = if let Some(memory) = &self.memory {
            Some(memory.history_gate(asid).await)
        } else {
            None
        };
        let _history_read = match &history_gate {
            Some(gate) => Some(gate.lock().await),
            None => None,
        };
        // Known empty history is cached too. Metadata or a live delta alone
        // cannot stand in for the first canonical history read.
        let initialized = match &self.memory {
            Some(memory) => memory.history_initialized(asid).await,
            None => true,
        };
        if let Some(mut snapshot) = self.mirror.get_snapshot(asid).await.filter(|_| initialized) {
            self.observe_runtime(&mut snapshot.info).await;
            return Ok(snapshot);
        }

        let before_read = if let Some(memory) = &self.memory {
            memory.history_read_revision(asid).await.unwrap_or_default()
        } else {
            (0, 0)
        };
        // The cold reads at once: the session, its newest history, and what
        // it still has pending. The revision above was taken before the
        // history read, as it was when these ran one after another.
        let (info, prepared, permissions, forms) = tokio::join!(
            self.agent.get_session(&asid.0),
            self.agent.prepare_timeline(&asid.0, INITIAL_TIMELINE_LIMIT),
            self.agent.get_pending_permissions(&asid.0),
            self.agent.get_pending_forms(&asid.0),
        );
        let mut info = info?;
        let prepared = prepared?;
        if info.context_usage.is_none() {
            if let Some(mut observed) = self.agent.observed_context_usage(&asid.0) {
                if observed.limit.is_none() {
                    observed.limit = info.limit.clone();
                } else if let (
                    Some(serde_json::Value::Object(dst)),
                    Some(serde_json::Value::Object(src)),
                ) = (observed.limit.as_mut(), info.limit.as_ref())
                {
                    for (k, v) in src {
                        dst.entry(k.clone()).or_insert_with(|| v.clone());
                    }
                }
                info.context_usage = Some(observed);
            }
        }
        self.stamp(&mut info);
        self.observe_runtime(&mut info).await;
        self.mirror.update_session(info.clone()).await;
        let timeline = prepared.items;
        if let (Some(memory), Some(gate)) = (&self.memory, &history_gate) {
            if !memory
                .initialize_prepared_history(
                    asid,
                    gate,
                    before_read,
                    timeline.clone(),
                    prepared.commit,
                )
                .await?
            {
                return Err(AgentError::NotAvailable(
                    "Session changed during initial history read".into(),
                ));
            }
        } else {
            if prepared.commit.is_some() {
                return Err(AgentError::Unsupported(
                    "stateful history requires atomic mirror acceptance".into(),
                ));
            }
            if !timeline.is_empty() {
                self.mirror
                    .upsert_timeline_items(asid, timeline.clone())
                    .await;
            }
        }

        // Anything raised while the stream was down was read back above:
        // `/api/event` is volatile and drops what happened during a
        // disconnect, so a permission prompt could otherwise be lost for good.
        let permissions = permissions.unwrap_or_else(|err| {
            tracing::debug!(asid = %asid.0, %err, "pending permission catch-up failed");
            Vec::new()
        });
        let forms = forms.unwrap_or_else(|err| {
            tracing::debug!(asid = %asid.0, %err, "pending form catch-up failed");
            Vec::new()
        });
        if !permissions.is_empty() || !forms.is_empty() {
            self.mirror_pending(asid, permissions, forms).await;
        }
        if let Some(memory) = &self.memory {
            if memory.inbox(asid).await.is_empty() {
                if let Ok(inbox) = self.agent.get_inbox(&asid.0).await {
                    if !inbox.is_empty() {
                        memory.set_inbox(asid, inbox).await;
                    }
                }
            }
        }

        if let Some(mut snapshot) = self.mirror.get_snapshot(asid).await {
            self.observe_runtime(&mut snapshot.info).await;
            Ok(snapshot)
        } else {
            Ok(AgentSessionSnapshot {
                info,
                timeline,
                permissions: Vec::new(),
                forms: Vec::new(),
                inbox: Vec::new(),
                seq: 1,
            })
        }
    }

    /// Explicit user refresh. Ordinary snapshot reads keep their retained rows.
    pub async fn refresh_snapshot(
        &self,
        asid: &AgentSessionId,
    ) -> Result<AgentSessionSnapshot, AgentError> {
        self.refresh_history(asid).await?;
        self.mirror.get_snapshot(asid).await.ok_or_else(|| {
            AgentError::NotAvailable("Session changed during refresh; refresh again".into())
        })
    }

    async fn refresh_history(&self, asid: &AgentSessionId) -> Result<(), AgentError> {
        let _permit = self
            .refresh_slots
            .try_acquire()
            .map_err(|_| AgentError::NotAvailable("Session refresh capacity exhausted".into()))?;
        tokio::time::timeout(
            std::time::Duration::from_secs(30),
            self.refresh_history_inner(asid),
        )
        .await
        .map_err(|_| AgentError::NotAvailable("Session refresh timed out".into()))?
    }

    async fn refresh_history_inner(&self, asid: &AgentSessionId) -> Result<(), AgentError> {
        self.agent.prepare_observed_session(&asid.0).await?;
        let memory = self
            .memory
            .as_ref()
            .ok_or_else(|| AgentError::Unsupported("explicit session refresh".into()))?;
        let (expected, incarnation) = memory.snapshot_read_revision(asid).await;
        let info = self.get_session(&asid.0).await?;
        let prepared = self
            .agent
            .prepare_timeline(&asid.0, INITIAL_TIMELINE_LIMIT)
            .await?;
        let timeline = prepared.items;
        let permissions = self.agent.get_pending_permissions(&asid.0).await?;
        let forms = self.agent.get_pending_forms(&asid.0).await?;
        let inbox = if memory.inbox(asid).await.is_empty() {
            self.agent.get_inbox(&asid.0).await.unwrap_or_default()
        } else {
            Vec::new()
        };
        let snapshot = AgentSessionSnapshot {
            info,
            timeline,
            permissions,
            forms,
            inbox,
            seq: 0,
        };
        memory
            .refresh_prepared_history(snapshot, (expected, incarnation), prepared.commit)
            .await?
            .ok_or_else(|| {
                AgentError::NotAvailable("Session changed during refresh; refresh again".into())
            })
    }

    /// New readers receive only the newest page. A reader resync names its
    /// oldest retained row so that corrections preserve its loaded window.
    pub(crate) async fn history_window(
        &self,
        asid: &AgentSessionId,
        cursor: Option<&str>,
        refresh: bool,
        limit: usize,
        if_seq: Option<u64>,
    ) -> Result<crate::agents::adapters::memory_mirror::history_window::HistoryWindow, AgentError>
    {
        use crate::agents::adapters::memory_mirror::history_window::MAX_WINDOW_RAW_ROWS;
        let memory = self
            .memory
            .as_ref()
            .ok_or_else(|| AgentError::Unsupported("history windows".into()))?;
        let just_loaded_cold = if refresh {
            self.refresh_history(asid).await?;
            true
        } else if !memory.history_initialized(asid).await {
            self.get_snapshot(asid).await?;
            true
        } else {
            self.agent.prepare_observed_session(&asid.0).await?;
            false
        };
        if just_loaded_cold && cursor.is_none() && self.agent.supports_earlier_timeline() {
            use crate::agents::domain::SOFT_MAX_SLICE_BYTES;
            for _ in 0..4 {
                let Some((raw_len, visible_blocks, retained_bytes)) =
                    memory.retained_density(asid).await
                else {
                    break;
                };
                if raw_len >= MAX_WINDOW_RAW_ROWS
                    || retained_bytes >= SOFT_MAX_SLICE_BYTES
                    || !is_activity_compressed(raw_len, visible_blocks, limit)
                {
                    break;
                }
                match self.load_earlier_single_batch(asid).await {
                    Ok(batch) if !batch.is_empty() => {}
                    _ => break,
                }
            }
        }
        let mut window = memory.history_window(asid, cursor, limit, if_seq).await?;
        self.observe_runtime(&mut window.snapshot.info).await;
        Ok(window)
    }

    /// The newest window of what the mirror already holds, or `None` when it
    /// holds no read history for the session. Never reads or wakes the agent.
    pub(crate) async fn retained_window(
        &self,
        asid: &AgentSessionId,
        cursor: Option<&str>,
        limit: usize,
        if_seq: Option<u64>,
    ) -> Result<
        Option<crate::agents::adapters::memory_mirror::history_window::HistoryWindow>,
        AgentError,
    > {
        let Some(memory) = self.memory.as_ref() else {
            return Ok(None);
        };
        if !memory.history_initialized(asid).await {
            return Ok(None);
        }
        match memory.history_window(asid, cursor, limit, if_seq).await {
            Ok(window) => Ok(Some(window)),
            // Evicted between the check and the read.
            Err(AgentError::HistoryCursorLost) if cursor.is_none() => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(crate) async fn history_page(
        &self,
        asid: &AgentSessionId,
        cursor: &str,
    ) -> Result<crate::agents::adapters::memory_mirror::history_window::HistoryPage, AgentError>
    {
        use crate::agents::adapters::memory_mirror::history_window::{
            MAX_PAGE_RAW_ROWS, PAGE_ROWS,
        };
        use crate::agents::domain::{count_visible_blocks, slice_wire_bytes, SOFT_MAX_SLICE_BYTES};
        let memory = self
            .memory
            .as_ref()
            .ok_or_else(|| AgentError::Unsupported("history windows".into()))?;
        let gate = memory.history_gate(asid).await;
        let _read = gate.lock().await;
        let boundary = memory.history_boundary(asid, cursor).await?;
        let cached = memory
            .history_page(asid, cursor, &boundary, &[], false)
            .await?;
        if !cached.items.is_empty() {
            let cached_visible = count_visible_blocks(&cached.items);
            let cached_bytes = slice_wire_bytes(&cached.items);
            let at_oldest = match cached.items.first() {
                Some(first) => memory.page_reaches_oldest_retained(asid, &first.id).await,
                None => true,
            };
            if !at_oldest
                || cached_bytes >= SOFT_MAX_SLICE_BYTES
                || !self.agent.supports_earlier_timeline()
                || !is_activity_compressed(cached.items.len(), cached_visible, PAGE_ROWS)
            {
                return Ok(cached);
            }
        }
        let had_cached = !cached.items.is_empty();
        let mut accumulated_fetched = Vec::new();
        let mut last_exhausted = false;
        // A refresh may rewind the provider cursor into already cached rows, or
        // a single 80-item batch may land entirely inside one long tool-call run.
        // Bound the work per request without treating overlap as end of history.
        for step in 0..6 {
            let revision = memory
                .history_read_revision(asid)
                .await
                .ok_or(AgentError::HistoryCursorLost)?;
            let prepared = self
                .agent
                .prepare_earlier_timeline(&asid.0, EARLIER_TIMELINE_LIMIT)
                .await?;
            let exhausted = prepared.items.is_empty();
            last_exhausted = exhausted;
            let source_ids: std::collections::HashSet<_> =
                prepared.items.iter().map(|row| row.id.clone()).collect();
            let mut fetched = memory
                .accept_earlier_window_history(
                    asid,
                    &gate,
                    revision,
                    prepared.items,
                    prepared.commit,
                )
                .await?;
            fetched.retain(|row| source_ids.contains(&row.id));
            if !had_cached && step == 0 {
                let page = memory
                    .fetched_history_page(asid, cursor, &boundary, fetched.clone(), exhausted)
                    .await?;
                let vis = count_visible_blocks(&page.items);
                if page.exhausted
                    || (!page.items.is_empty()
                        && (!is_activity_compressed(page.items.len(), vis, PAGE_ROWS)
                            || page.items.len() >= MAX_PAGE_RAW_ROWS
                            || slice_wire_bytes(&page.items) >= SOFT_MAX_SLICE_BYTES))
                {
                    return Ok(page);
                }
            }
            accumulated_fetched.extend(fetched);
            let merged = memory
                .history_page(asid, cursor, &boundary, &accumulated_fetched, exhausted)
                .await?;
            let vis = count_visible_blocks(&merged.items);
            if exhausted
                || merged.items.len() >= MAX_PAGE_RAW_ROWS
                || slice_wire_bytes(&merged.items) >= SOFT_MAX_SLICE_BYTES
                || (!merged.items.is_empty()
                    && !is_activity_compressed(merged.items.len(), vis, PAGE_ROWS))
            {
                return Ok(merged);
            }
        }
        memory
            .history_page(
                asid,
                cursor,
                &boundary,
                &accumulated_fetched,
                last_exhausted,
            )
            .await
    }

    async fn load_earlier_single_batch(
        &self,
        asid: &AgentSessionId,
    ) -> Result<Vec<crate::agents::domain::TimelineItem>, AgentError> {
        if let Some(memory) = &self.memory {
            let gate = memory.history_gate(asid).await;
            let _read = gate.lock().await;
            let revision = memory
                .history_read_revision(asid)
                .await
                .ok_or(AgentError::HistoryCursorLost)?;
            let prepared = self
                .agent
                .prepare_earlier_timeline(&asid.0, EARLIER_TIMELINE_LIMIT)
                .await?;
            return memory
                .accept_earlier_history(asid, &gate, revision, prepared.items, prepared.commit)
                .await;
        }
        let prepared = self
            .agent
            .prepare_earlier_timeline(&asid.0, EARLIER_TIMELINE_LIMIT)
            .await?;
        if prepared.commit.is_some() {
            return Err(AgentError::Unsupported(
                "stateful history requires atomic mirror acceptance".into(),
            ));
        }
        if !prepared.items.is_empty() {
            self.mirror
                .upsert_timeline_items(asid, prepared.items.clone())
                .await;
        }
        Ok(prepared.items)
    }

    /// One older history page, kept in the mirror so a later snapshot still has it.
    pub async fn load_earlier_timeline(
        &self,
        asid: &AgentSessionId,
    ) -> Result<Vec<crate::agents::domain::TimelineItem>, AgentError> {
        use crate::agents::adapters::memory_mirror::history_window::MAX_PAGE_RAW_ROWS;
        use crate::agents::domain::{count_visible_blocks, slice_wire_bytes, SOFT_MAX_SLICE_BYTES};
        let mut combined = self.load_earlier_single_batch(asid).await?;
        if combined.is_empty() {
            return Ok(combined);
        }
        for _ in 0..4 {
            let vis = count_visible_blocks(&combined);
            if combined.len() >= MAX_PAGE_RAW_ROWS
                || slice_wire_bytes(&combined) >= SOFT_MAX_SLICE_BYTES
                || !is_activity_compressed(combined.len(), vis, EARLIER_TIMELINE_LIMIT)
            {
                break;
            }
            let mut older = match self.load_earlier_single_batch(asid).await {
                Ok(batch) if !batch.is_empty() => batch,
                _ => break,
            };
            older.append(&mut combined);
            combined = older;
        }
        Ok(combined)
    }

    /// Re-read the permissions and forms OpenCode still considers pending.
    pub async fn catch_up_pending(&self, asid: &AgentSessionId) {
        let permissions = self
            .agent
            .get_pending_permissions(&asid.0)
            .await
            .unwrap_or_else(|err| {
                tracing::debug!(asid = %asid.0, %err, "pending permission catch-up failed");
                Vec::new()
            });
        let forms = self
            .agent
            .get_pending_forms(&asid.0)
            .await
            .unwrap_or_else(|err| {
                tracing::debug!(asid = %asid.0, %err, "pending form catch-up failed");
                Vec::new()
            });
        if permissions.is_empty() && forms.is_empty() {
            return;
        }
        self.mirror_pending(asid, permissions, forms).await;
    }

    pub async fn get_events_after(
        &self,
        asid: &AgentSessionId,
        after_seq: u64,
    ) -> Option<Vec<crate::agents::domain::AgentDomainEvent>> {
        self.mirror.get_events_after(asid, after_seq).await
    }

    pub async fn switch_model(
        &self,
        asid: &AgentSessionId,
        model: &ModelRef,
    ) -> Result<(), AgentError> {
        self.agent.switch_model(&asid.0, model).await
    }

    pub async fn get_catalog(&self, directory: Option<&str>) -> Result<AgentCatalog, AgentError> {
        self.agent.get_catalog(directory).await
    }

    pub async fn get_catalog_for_session(
        &self,
        session: Option<&str>,
        directory: Option<&str>,
    ) -> Result<AgentCatalog, AgentError> {
        self.agent.get_catalog_for_session(session, directory).await
    }

    pub async fn get_vcs_diff(
        &self,
        asid: &AgentSessionId,
        mode: &str,
    ) -> Result<Vec<FileDiffItem>, AgentError> {
        self.agent.get_vcs_diff(&asid.0, mode).await
    }

    pub async fn revert_session(
        &self,
        asid: &AgentSessionId,
        message_id: &str,
    ) -> Result<(), AgentError> {
        self.agent.revert_session(&asid.0, message_id).await?;
        let timeline = self
            .agent
            .get_timeline(&asid.0, INITIAL_TIMELINE_LIMIT)
            .await
            .unwrap_or_default();
        if !timeline.is_empty() {
            self.mirror.upsert_timeline_items(asid, timeline).await;
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::agents::domain::*;
    use crate::agents::ports::agent::AgentFuture;
    use std::sync::Mutex;

    #[tokio::test]
    async fn retained_snapshot_requires_canonical_history_and_preserves_known_empty() {
        let row = TimelineItem {
            id: "answer".into(),
            message_id: "answer".into(),
            role: TimelineRole::Assistant,
            part: AgentPart::Text {
                text: "retained answer".into(),
            },
            seq: 1,
            updated_ms: 1,
            ordinal: 0,
            attachments: None,
            image_assets: None,
            generation: None,
            origin: None,
        };
        for history in [vec![row], vec![]] {
            let preparation_log = Arc::new(Mutex::new(Vec::new()));
            let mut agent = crate::test_support::FakeAgent::new("codex")
                .with_sessions(&[("restored", 1)])
                .with_timeline(history.clone());
            agent.preparation_log = Some(preparation_log.clone());
            let mirror =
                Arc::new(crate::agents::adapters::memory_mirror::MemoryMirror::for_agent("codex"));
            let asid = AgentSessionId("restored".into());
            mirror
                .update_session(crate::test_support::fake_session("restored", 1))
                .await;
            let service = SessionService::with_memory_mirror(Arc::new(agent), mirror);

            // Metadata exists before opening, but must not truncate history.
            assert!(service.retained_snapshot(&asid).await.is_none());
            assert!(preparation_log.lock().unwrap().is_empty());
            let loaded = service.get_snapshot(&asid).await.unwrap();
            assert_eq!(loaded.timeline.len(), history.len());
            assert_eq!(
                loaded.timeline.first().map(|item| &item.part),
                history.first().map(|item| &item.part)
            );
            preparation_log.lock().unwrap().clear();

            // A genuinely empty canonical read is retained too, without
            // activating another follower when the desktop peeks or refreshes.
            let retained = service.retained_snapshot(&asid).await.unwrap();
            assert_eq!(retained.timeline, loaded.timeline);
            assert!(preparation_log.lock().unwrap().is_empty());
        }
    }

    /// A page-capable fake kept here so route tests exercise the same service.
    pub(crate) struct PageAgent {
        pub inner: crate::test_support::FakeAgent,
        pub queries: Arc<Mutex<Vec<(bool, SessionQuery)>>>,
    }

    impl PageAgent {
        pub fn new(kind: &'static str) -> Self {
            Self {
                inner: crate::test_support::FakeAgent::new(kind)
                    .with_sessions(&[("older", 10), ("newer", 30)]),
                queries: Arc::default(),
            }
        }
    }

    macro_rules! delegate {
        ($($name:ident($($arg:ident: $ty:ty),*) -> $out:ty;)*) => {
            $(fn $name<'a>(&'a self, $($arg: $ty),*) -> AgentFuture<'a, $out> {
                self.inner.$name($($arg),*)
            })*
        };
    }

    impl AgentPort for PageAgent {
        fn kind(&self) -> &'static str {
            self.inner.kind
        }

        fn list_sessions<'a>(
            &'a self,
            query: &'a SessionQuery,
        ) -> AgentFuture<'a, Vec<AgentSessionInfo>> {
            self.queries.lock().unwrap().push((false, query.clone()));
            self.inner.list_sessions(query)
        }

        fn list_sessions_page<'a>(
            &'a self,
            query: &'a SessionQuery,
        ) -> AgentFuture<'a, SessionPage> {
            self.queries.lock().unwrap().push((true, query.clone()));
            Box::pin(async move {
                Ok(SessionPage {
                    data: self.inner.sessions.clone(),
                    cursor: SessionCursor {
                        next: Some("next+/=".into()),
                        previous: Some("previous-/=".into()),
                    },
                })
            })
        }

        delegate! {
            probe() -> bool;
            list_projects() -> Vec<AgentProject>;
            create_session(directory: Option<&'a str>, model: Option<&'a ModelRef>, mode: Option<&'a str>) -> AgentSessionInfo;
            get_session(session_id: &'a str) -> AgentSessionInfo;
            send_prompt(session_id: &'a str, text: &'a str, attachments: &'a [String], delivery: Option<&'a str>) -> ();
            revert_session(session_id: &'a str, message_id: &'a str) -> ();
            interrupt(session_id: &'a str) -> ();
            switch_model(session_id: &'a str, model: &'a ModelRef) -> ();
            switch_mode(session_id: &'a str, mode: &'a str) -> ();
            find_files(query: &'a str, limit: usize, directory: Option<&'a str>) -> Vec<serde_json::Value>;
            reply_permission(session_id: &'a str, request_id: &'a str, decision: PermissionDecision, message: Option<&'a str>) -> ();
            reply_form(session_id: &'a str, form_id: &'a str, answers: serde_json::Value) -> ();
            get_catalog(directory: Option<&'a str>) -> AgentCatalog;
            get_vcs_diff(session_id: &'a str, mode: &'a str) -> Vec<FileDiffItem>;
            get_pending_permissions(session_id: &'a str) -> Vec<PermissionRequest>;
            get_pending_forms(session_id: &'a str) -> Vec<FormRequest>;
            get_timeline(session_id: &'a str, limit: usize) -> Vec<TimelineItem>;
        }
    }

    #[tokio::test]
    async fn session_page_overlays_markers_without_refetch_or_reordering() {
        let agent = Arc::new(PageAgent::new("opencode"));
        let mirror =
            Arc::new(crate::agents::adapters::memory_mirror::MemoryMirror::for_agent("opencode"));
        let mut cached = crate::test_support::fake_session("older", 999);
        cached.time_idle = Some(80);
        cached.time_viewed = Some(70);
        mirror.update_session(cached).await;
        let service = SessionService::with_memory_mirror(agent.clone(), mirror);
        let query = SessionQuery {
            limit: Some(50),
            ..Default::default()
        };
        let page = service.list_sessions_page(&query).await.unwrap();
        assert_eq!(
            page.data
                .iter()
                .map(|s| s.asid.0.as_str())
                .collect::<Vec<_>>(),
            ["older", "newer"]
        );
        assert_eq!(page.data[0].updated_ms, 10);
        assert_eq!(page.data[0].time_idle, Some(80));
        assert_eq!(page.data[0].time_viewed, Some(70));
        assert!(page.data.iter().all(|s| s.agent_id == "opencode"));
        assert_eq!(page.cursor.next.as_deref(), Some("next+/="));
        assert_eq!(page.cursor.previous.as_deref(), Some("previous-/="));
        assert_eq!(*agent.queries.lock().unwrap(), [(true, query)]);
    }
}
