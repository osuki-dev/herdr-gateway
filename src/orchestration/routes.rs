use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};

use super::{
    candidate_display, candidate_key, concise_excerpt, is_account_limits_exhausted,
    is_quota_or_capacity_error, parse_verdict, store, ChangedFile, PipelineStep, ReviewerSpec, Run,
    Start,
};
use crate::agents::domain::{AgentPart, AgentSessionId, TimelineRole};
use crate::tasks::{
    domain::{
        now_ms, ForwardingContext, PrincipalKind, Requested, TaskBinding, TaskId, TaskKind,
        TaskOrigin, TaskPrincipal, TaskState,
    },
    service::{DelegateRequest, Delivery, TaskView},
};
use crate::{api_error, require_device, ApiResult, AppState};

pub(crate) fn mount(router: Router<AppState>) -> Router<AppState> {
    router
        .route("/api/orchestrations", get(list).post(start))
        .route("/api/orchestrations/audit", post(start_audit))
        .route("/api/orchestrations/{id}", get(read))
        .route("/api/orchestrations/{id}/review", post(trigger_review))
        .route("/api/orchestrations/{id}/advisor", post(ask_advisor))
        .route("/api/orchestrations/{id}/approve", post(approve))
        .route("/api/orchestrations/{id}/rework", post(rework))
        .route("/api/orchestrations/{id}/cancel", post(cancel))
}

pub(super) fn internal(error: impl std::fmt::Display) -> (StatusCode, Json<Value>) {
    tracing::warn!(%error, "orchestration request failed");
    api_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "orchestration_failed",
        "Could not read or persist orchestration",
    )
}

async fn list(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Json<Value>> {
    require_device(&state, &headers)?;
    let mut runs = store::list(&state.db).await.map_err(internal)?;
    reconcile_active_runs(&state, &mut runs).await;
    Ok(Json(json!({"runs": runs})))
}

fn reconcile_lock(run_id: &str) -> std::sync::Arc<tokio::sync::Mutex<()>> {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock};
    static LOCKS: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    if guard.len() > 256 {
        guard.retain(|_, lock| Arc::strong_count(lock) > 1);
    }
    guard
        .entry(run_id.to_string())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

fn run_needs_reconcile(run: &Run) -> bool {
    matches!(run.state.mao_phase.as_str(), "coding" | "reviewing")
        || run.state.advisor_task_id.is_some()
}

fn extract_task_ids_from_text(raw: &str, out: &mut Vec<String>) {
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i + 10 < bytes.len() {
        if bytes[i] == b't'
            && bytes[i + 1] == b'_'
            && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
        {
            let mut end = i + 2;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_' || bytes[end] == b'-')
            {
                end += 1;
            }
            let len = end - i;
            if (16..=40).contains(&len) {
                let candidate = &raw[i..end];
                if !out.iter().any(|existing| existing == candidate) {
                    out.push(candidate.to_string());
                }
            }
            i = end;
        } else {
            i += 1;
        }
    }
}

/// Load the orchestration task tree plus any top-level subtasks spawned from
/// `coder_asid` via shared-runtime Muqun MCP tools (`TokenBinding::Runtime`
/// intentionally files `tasks.delegate` and `exec.run` with `parent = None`).
async fn load_orchestration_tasks(
    state: &AppState,
    run: &Run,
    root_id: &str,
) -> anyhow::Result<Vec<TaskView>> {
    let mut tasks = state
        .tasks
        .tree(&TaskId(root_id.to_string()), None, 1000)
        .await?;
    let Some(ref asid) = run.state.coder_asid else {
        return Ok(tasks);
    };
    let coder_agent = run.effective_coder().agent;
    let Some(manager) = state.agent_runtime.manager_for_agent(&coder_agent).await else {
        return Ok(tasks);
    };
    let Ok(snapshot) = manager
        .sessions()
        .get_snapshot(&AgentSessionId(asid.clone()))
        .await
    else {
        return Ok(tasks);
    };
    let mut candidate_tids: Vec<String> = Vec::new();
    for item in &snapshot.timeline {
        if let AgentPart::Tool(tc) = &item.part {
            let lname = tc.name.to_ascii_lowercase();
            if lname.contains("tasks_delegate")
                || lname.contains("tasks.delegate")
                || lname.contains("tasks_send")
                || lname.contains("tasks.send")
                || lname.contains("exec_run")
                || lname.contains("exec.run")
                || lname.contains("tasks_wait")
                || lname.contains("tasks.wait")
            {
                if let Some(ref out) = tc.output {
                    extract_task_ids_from_text(&out.to_string(), &mut candidate_tids);
                }
                if let Some(ref content) = tc.content {
                    extract_task_ids_from_text(&content.to_string(), &mut candidate_tids);
                }
                extract_task_ids_from_text(&tc.input.to_string(), &mut candidate_tids);
            }
        }
    }
    let min_created = run.created_ms.saturating_sub(5_000);
    for tid in candidate_tids.into_iter().take(24) {
        if tid == root_id || tasks.iter().any(|t| t.task_id == tid) {
            continue;
        }
        if let Ok(sub_tree) = state.tasks.tree(&TaskId(tid), None, 32).await {
            for view in sub_tree {
                if view.created_ms >= min_created
                    && !tasks
                        .iter()
                        .any(|existing| existing.task_id == view.task_id)
                {
                    tasks.push(view);
                }
            }
        }
    }
    Ok(tasks)
}

async fn collect_session_user_goals(
    state: &AppState,
    coder_agent: &str,
    coder_asid: Option<&str>,
    fallback_goal: &str,
) -> String {
    let Some(asid) = coder_asid else {
        return fallback_goal.to_string();
    };
    let Some(manager) = state.agent_runtime.manager_for_agent(coder_agent).await else {
        return fallback_goal.to_string();
    };
    let Ok(snapshot) = manager
        .sessions()
        .get_snapshot(&AgentSessionId(asid.to_string()))
        .await
    else {
        return fallback_goal.to_string();
    };
    let mut prompts: Vec<String> = Vec::new();
    for item in &snapshot.timeline {
        if item.role == TimelineRole::User {
            if let AgentPart::Text { text } = &item.part {
                let clean = text.trim();
                if !clean.is_empty() && !clean.starts_with("You coordinate this software task") {
                    prompts.push(concise_excerpt(clean, 360));
                }
            }
        }
    }
    if prompts.is_empty() {
        return fallback_goal.to_string();
    }
    let start = prompts.len().saturating_sub(6);
    prompts[start..]
        .iter()
        .enumerate()
        .map(|(i, p)| format!("{}. {p}", i + 1))
        .collect::<Vec<_>>()
        .join("\n")
}

async fn reconcile_active_runs(state: &AppState, runs: &mut [Run]) {
    for run in runs {
        if run_needs_reconcile(run) {
            let lock = reconcile_lock(&run.id);
            let _guard = lock.lock().await;
            if let Ok(Some(fresh)) = store::read(&state.db, run.id.clone()).await {
                *run = fresh;
            }
            if !run_needs_reconcile(run) {
                continue;
            }
            if let Ok(recovered) = store::recover(&state.db, run.clone()).await {
                *run = recovered;
            }
            if let Some(root) = run.task_id.clone() {
                if let Ok(mut tasks) = load_orchestration_tasks(state, run, &root).await {
                    let _ = reconcile_pipeline(state, run, &mut tasks, &root).await;
                }
            }
        }
    }
}

/// Event-driven + periodic background reconciler so Gateway-managed Coder ⇄ Reviewer
/// runs advance immediately when tasks settle, even when Desktop/Apps are disconnected.
pub(crate) fn spawn_reconciler(state: AppState) {
    let mut events = state.task_events.subscribe();
    tokio::spawn(async move {
        use crate::tasks::events::TaskDomainEvent;
        use tokio::sync::broadcast::error::{RecvError, TryRecvError};
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(4));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let should_check = tokio::select! {
                _ = interval.tick() => true,
                ev = events.recv() => match ev {
                    Ok(TaskDomainEvent::Updated { task, .. }) => matches!(
                        task.state,
                        TaskState::Done
                            | TaskState::IdleUnconfirmed
                            | TaskState::Failed
                            | TaskState::Cancelled
                    ),
                    Ok(_) => false,
                    Err(RecvError::Lagged(_)) => true,
                    Err(RecvError::Closed) => return,
                },
            };
            if !should_check {
                continue;
            }
            // Coalesce burst task transitions before reading the store.
            tokio::time::sleep(std::time::Duration::from_millis(60)).await;
            while let Ok(_) | Err(TryRecvError::Lagged(_)) = events.try_recv() {}
            let Ok(mut runs) = store::list(&state.db).await else {
                continue;
            };
            if runs.iter().any(run_needs_reconcile) {
                reconcile_active_runs(&state, &mut runs).await;
            }
        }
    });
}

async fn read(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    require_device(&state, &headers)?;
    let run = store::read(&state.db, id)
        .await
        .map_err(internal)?
        .ok_or_else(|| {
            api_error(
                StatusCode::NOT_FOUND,
                "orchestration_not_found",
                "Orchestration not found",
            )
        })?;
    view(&state, run).await
}

pub(super) fn agent_asid(binding: &TaskBinding) -> Option<(String, String)> {
    match binding {
        TaskBinding::AgentSession { agent_id, asid } => Some((agent_id.clone(), asid.clone())),
        _ => None,
    }
}

async fn link_child_session(
    state: &AppState,
    parent_asid: Option<&str>,
    child_agent: &str,
    child_asid: Option<&str>,
    task_id: Option<&str>,
) {
    let (Some(p_asid), Some(c_asid)) = (
        parent_asid.map(str::trim).filter(|s| !s.is_empty()),
        child_asid.map(str::trim).filter(|s| !s.is_empty()),
    ) else {
        return;
    };
    if p_asid == c_asid {
        return;
    }
    let _ = store::record_session_parent(
        &state.db,
        c_asid.to_string(),
        p_asid.to_string(),
        task_id.map(str::to_string),
        now_ms(),
    )
    .await;
    if let Some(mgr) = state.agent_runtime.manager_for_agent(child_agent).await {
        let _ = mgr
            .mirror()
            .merge_session_fields(
                &AgentSessionId(c_asid.to_string()),
                crate::agents::adapters::memory_mirror::SessionPatch {
                    parent_id: Some(p_asid.to_string()),
                    ..Default::default()
                },
            )
            .await;
    }
}

fn candidate_agent_key(spec: &ReviewerSpec) -> String {
    format!(
        "agent:{}|{}",
        spec.agent.trim().to_ascii_lowercase(),
        spec.machine
            .as_deref()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
    )
}

pub(super) fn mark_candidate_exhausted(
    exhausted: &mut Vec<String>,
    spec: &ReviewerSpec,
    agent_wide: bool,
) {
    let key = candidate_key(spec);
    if !exhausted.contains(&key) {
        exhausted.push(key);
    }
    if agent_wide || spec.model.is_none() {
        let akey = candidate_agent_key(spec);
        if !exhausted.contains(&akey) {
            exhausted.push(akey);
        }
    }
}

pub(super) fn is_candidate_exhausted(exhausted: &[String], spec: &ReviewerSpec) -> bool {
    let key = candidate_key(spec);
    let akey = candidate_agent_key(spec);
    if exhausted.contains(&key) || exhausted.contains(&akey) {
        return true;
    }
    if spec.model.is_none() {
        let agent_prefix = format!("{}|", spec.agent.trim().to_ascii_lowercase());
        let machine_suffix = format!(
            "|{}",
            spec.machine
                .as_deref()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
        );
        if exhausted
            .iter()
            .any(|e| e.starts_with(&agent_prefix) && e.ends_with(&machine_suffix))
        {
            return true;
        }
    }
    false
}

pub(super) fn is_self_machine(state: &AppState, machine: Option<&str>) -> bool {
    crate::fleet::manifest::is_self(
        machine,
        &state.config.server_id,
        &state.config.label,
        &state.peers.selectors(),
    )
}

fn dispatch_cwd_for_machine(
    state: &AppState,
    local_cwd: &str,
    machine: Option<&str>,
    review_only: bool,
) -> Option<String> {
    if is_self_machine(state, machine) {
        return Some(local_cwd.to_string());
    }
    if review_only {
        // Remote Reviewer receives full diff/evidence in its prompt; let the peer
        // open in its own default/home directory so cross-OS paths never fail.
        return None;
    }
    if local_cwd.starts_with('~') {
        return Some(local_cwd.to_string());
    }
    if let Some(home) = dirs::home_dir().and_then(|h| h.canonicalize().ok()) {
        let canonical = std::path::Path::new(local_cwd)
            .canonicalize()
            .unwrap_or_else(|_| std::path::PathBuf::from(local_cwd));
        if let Ok(rel) = canonical.strip_prefix(&home) {
            let rel_str = rel.to_string_lossy();
            return Some(if rel_str.is_empty() {
                "~".to_string()
            } else {
                format!("~/{rel_str}")
            });
        }
    }
    None
}

fn peer_supports_isolated_session(agent: &str) -> bool {
    matches!(
        agent.trim().to_ascii_lowercase().as_str(),
        "claude" | "cursor" | "antigravity" | "copilot" | "qoder" | "fx"
    )
}

/// Returns `Err((reason, agent_wide))` if the candidate is disconnected, missing
/// required MCP tools, or has exhausted its account/model rate window.
pub(super) async fn check_candidate_quota(
    state: &AppState,
    spec: &ReviewerSpec,
    require_mcp: bool,
) -> Result<(), (String, bool)> {
    if let Some(ref machine) = spec.machine {
        if !is_self_machine(state, Some(machine.as_str())) {
            if !peer_supports_isolated_session(&spec.agent) {
                return Err((
                    format!(
                        "agent `{}` cannot run isolated sessions on remote computer `{machine}`",
                        spec.agent
                    ),
                    true,
                ));
            }
            let Some(peer) = state.peers.resolve(machine).await else {
                return Err((format!("computer `{machine}` is not linked"), true));
            };
            match state.peers.reachability(&peer, now_ms()) {
                Some(false) => {
                    return Err((format!("computer `{machine}` is unreachable"), true));
                }
                None => {
                    state.peers.refresh_later(state, peer.clone());
                }
                Some(true) => {}
            }
            if let Some(manifest) = state.peers.manifest_of(&peer).await {
                if let Some(agents) = manifest.get("agents").and_then(|v| v.as_array()) {
                    if !agents.is_empty()
                        && !agents.iter().any(|a| {
                            let id_ok = a
                                .get("id")
                                .and_then(|v| v.as_str())
                                .is_some_and(|id| id.eq_ignore_ascii_case(&spec.agent));
                            let status_ok = a
                                .get("status")
                                .and_then(|v| v.as_str())
                                .is_none_or(|st| matches!(st, "connected" | "reachable"));
                            id_ok && status_ok
                        })
                    {
                        return Err((
                            format!("agent `{}` is not available on `{machine}`", spec.agent),
                            true,
                        ));
                    }
                }
            }
            return Ok(());
        }
    }
    let Some(manager) = state
        .agent_runtime
        .request_manager_for_agent(&spec.agent)
        .await
    else {
        return Err((format!("agent `{}` is not connected", spec.agent), true));
    };
    if require_mcp
        && (!crate::mcp::inject::enabled(&state.config) || !manager.agent().adds_mcp_servers())
    {
        return Err((
            format!("agent `{}` has no Muqun MCP tools", spec.agent),
            true,
        ));
    }
    if let Ok(limits) = manager.account_limits(false).await {
        if let Some((reason, agent_wide)) =
            is_account_limits_exhausted(&limits, spec.model.as_deref())
        {
            return Err((reason, agent_wide));
        }
    }
    Ok(())
}

pub(super) fn fallback_preference_rank(agent: &str) -> u8 {
    match agent.to_ascii_lowercase().as_str() {
        "codex" => 0,
        "opencode" => 1,
        "antigravity" => 2,
        "claude" => 3,
        "cursor" => 4,
        "copilot" => 5,
        "fx" => 6,
        "deepseek" => 7,
        "pi" => 8,
        "qoder" => 9,
        _ => 10,
    }
}

pub(super) async fn select_fallback_candidate(
    state: &AppState,
    pool: &[ReviewerSpec],
    exhausted: &[String],
    avoid_agent: Option<&str>,
    require_mcp: bool,
) -> Option<ReviewerSpec> {
    let dynamic_pool: Vec<ReviewerSpec>;
    let candidates: &[ReviewerSpec] = if !pool.is_empty() {
        pool
    } else {
        let mut ranked: Vec<(u8, u8, ReviewerSpec)> = Vec::new();
        for mgr in state.agent_runtime.all_managers().await {
            let kind = mgr.agent().kind().to_string();
            let low_quota_tier = match mgr.account_limits(false).await {
                Ok(limits) => match super::account_limits_min_remaining_pct(&limits, None) {
                    Some(pct) if pct < 5.0 => 1,
                    _ => 0,
                },
                Err(_) => 0,
            };
            ranked.push((
                low_quota_tier,
                fallback_preference_rank(&kind),
                ReviewerSpec {
                    agent: kind,
                    model: None,
                    variant: None,
                    machine: None,
                },
            ));
        }
        ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        dynamic_pool = ranked.into_iter().map(|(_, _, spec)| spec).collect();
        &dynamic_pool
    };

    for prefer_different in [true, false] {
        for candidate in candidates {
            let same_as_avoided =
                avoid_agent.is_some_and(|a| a.eq_ignore_ascii_case(candidate.agent.as_str()));
            if prefer_different && same_as_avoided {
                continue;
            }
            if !prefer_different && !same_as_avoided {
                continue;
            }
            if is_candidate_exhausted(exhausted, candidate) {
                continue;
            }
            if check_candidate_quota(state, candidate, require_mcp)
                .await
                .is_ok()
            {
                return Some(candidate.clone());
            }
        }
    }
    None
}

fn pool_instruction_for(run: &Run) -> Option<String> {
    if !run.state.worker_statuses.is_empty() {
        let text = super::router::format_shepherd_lead_instruction(
            &run.state.worker_statuses,
            run.effective_reviewer().as_ref(),
            &[],
        );
        if !text.is_empty() {
            return Some(text);
        }
    }
    if let Some(ref rd) = run.state.route_decision {
        if !rd.candidates.is_empty() {
            let text = super::router::format_advisor_coordinator_instruction(
                &rd.candidates,
                run.effective_reviewer().as_ref(),
            );
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    if run.request.agent_pool.is_empty() {
        return None;
    }
    let text = super::format_agent_pool_instruction(&run.request.agent_pool);
    (!text.is_empty()).then_some(text)
}

pub(super) fn task_failure_reason(task: &TaskView) -> String {
    let mut parts = Vec::new();
    if let Some(summary) = task
        .summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(summary);
    }
    if let Some(progress) = task
        .progress
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !parts.contains(&progress) {
            parts.push(progress);
        }
    }
    if let Some(reason) = task.reason.map(str::trim).filter(|s| !s.is_empty()) {
        if !parts.contains(&reason) {
            parts.push(reason);
        }
    }
    parts.join(" · ")
}

pub(super) async fn latest_assistant_text(
    state: &AppState,
    agent_id: &str,
    asid: &str,
) -> Option<String> {
    let manager = state.agent_runtime.manager_for_agent(agent_id).await?;
    let snapshot = manager
        .sessions()
        .get_snapshot(&AgentSessionId(asid.to_string()))
        .await
        .ok()?;
    let last_msg_id = snapshot
        .timeline
        .iter()
        .rev()
        .find(|item| {
            item.role == TimelineRole::Assistant && matches!(item.part, AgentPart::Text { .. })
        })?
        .message_id
        .clone();
    let mut text = String::new();
    for item in &snapshot.timeline {
        if item.role == TimelineRole::Assistant && item.message_id == last_msg_id {
            if let AgentPart::Text { text: chunk } = &item.part {
                if !text.is_empty() && !chunk.is_empty() {
                    text.push('\n');
                }
                text.push_str(chunk);
            }
        }
    }
    (!text.trim().is_empty()).then_some(text)
}

fn is_internal_step_task(task: &TaskView, run_task_ref: &str) -> bool {
    let review_prefix = format!("{run_task_ref}:review:");
    let rework_prefix = format!("{run_task_ref}:rework:");
    let failover_prefix = format!("{run_task_ref}:failover:");
    let advisor_prefix = format!("{run_task_ref}:advisor:");
    task.client_ref.as_deref().is_some_and(|cref| {
        cref.starts_with(&review_prefix)
            || cref.starts_with(&rework_prefix)
            || cref.starts_with(&failover_prefix)
            || cref.starts_with(&advisor_prefix)
    })
}

fn extract_subtasks_view(tasks: &[TaskView], root_id: &str, run_task_ref: &str) -> Vec<Value> {
    tasks
        .iter()
        .filter(|task| task.task_id != root_id && !is_internal_step_task(task, run_task_ref))
        .take(32)
        .map(|task| {
            let (agent_id, asid, machine) = match &task.binding {
                TaskBinding::AgentSession { agent_id, asid } => {
                    (Some(agent_id.clone()), Some(asid.clone()), None)
                }
                TaskBinding::Peer { peer_name, .. } => (None, None, Some(peer_name.clone())),
                TaskBinding::Pane { agent_id, .. } => (agent_id.clone(), None, None),
                TaskBinding::None => (None, None, None),
            };
            json!({
                "task_id": task.task_id,
                "title": task.title,
                "goal": concise_excerpt(&task.goal, 180),
                "kind": match task.kind {
                    TaskKind::Delegation => "delegation",
                    TaskKind::Command => "command",
                },
                "state": task.state,
                "agent_id": agent_id,
                "asid": asid,
                "machine": machine,
                "summary": task.summary.as_deref().map(|s| concise_excerpt(s, 220)),
                "progress": task.progress,
                "updated_ms": task.updated_ms,
            })
        })
        .collect()
}

fn collect_task_tree_evidence(tasks: &[TaskView], root_id: &str, run_task_ref: &str) -> String {
    let mut lines = Vec::new();
    for task in tasks {
        if is_internal_step_task(task, run_task_ref) {
            continue;
        }
        if task.task_id == root_id && !matches!(task.binding, TaskBinding::Peer { .. }) {
            continue;
        }
        let target_label = match &task.binding {
            TaskBinding::Peer {
                peer_name,
                remote_task_id,
                ..
            } => {
                if remote_task_id.is_empty() {
                    format!("peer:{peer_name}")
                } else {
                    format!("peer:{peer_name}#{remote_task_id}")
                }
            }
            TaskBinding::AgentSession { agent_id, asid } => format!("session:{agent_id}#{asid}"),
            TaskBinding::Pane {
                session_id,
                pane_id,
                agent_id,
                ..
            } => match agent_id.as_deref() {
                Some(agent) => format!("pane:{agent}@{session_id}/{pane_id}"),
                None => format!("pane:{session_id}/{pane_id}"),
            },
            TaskBinding::None => "local".to_string(),
        };
        let kind_label = match task.kind {
            TaskKind::Delegation => "delegation",
            TaskKind::Command => "command",
        };
        let exit_note = task
            .exit_code
            .map(|c| format!(" exit={c}"))
            .unwrap_or_default();
        let goal_excerpt = concise_excerpt(&task.goal, 140);
        let summary_excerpt = task
            .summary
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| format!(" | summary: {}", concise_excerpt(s, 200)))
            .unwrap_or_default();
        lines.push(format!(
            "- {} [{}, {}, {:?}{}] target={} | {}{}",
            task.task_id,
            kind_label,
            target_label,
            task.state,
            exit_note,
            target_label,
            goal_excerpt,
            summary_excerpt
        ));
        if lines.len() >= 24 {
            break;
        }
    }
    if lines.is_empty() {
        String::new()
    } else {
        format!(
            "=== Muqun MCP & Remote Computer Tasks ===\n{}\n",
            lines.join("\n")
        )
    }
}

#[allow(clippy::too_many_arguments)]
async fn collect_deliverables(
    state: &AppState,
    agent_id: &str,
    asid: Option<&str>,
    cwd: &str,
    goal: &str,
    coder_summary: &str,
    base_commit: Option<&str>,
    base_commits: &std::collections::BTreeMap<String, String>,
    base_worktree_fingerprints: &std::collections::BTreeMap<String, String>,
    tasks: &[TaskView],
    root_task_id: &str,
    run_task_ref: &str,
) -> (Vec<ChangedFile>, String) {
    let mut files = Vec::new();
    let mut summary = String::new();
    let combined_goal = if coder_summary.trim().is_empty() {
        goal.to_string()
    } else {
        format!("{goal}\n{coder_summary}")
    };
    let discovered = super::discover_git_repos(cwd, &combined_goal);
    let has_local_git = !discovered.is_empty() || !base_commits.is_empty();
    let had_local_baseline = !base_worktree_fingerprints.is_empty();

    if has_local_git {
        let dir = cwd.trim().to_string();
        let goal_owned = combined_goal;
        let base_map = base_commits.clone();
        let fp_map = base_worktree_fingerprints.clone();
        let base = base_commit.map(str::to_string);
        if let Ok((local_files, local_summary)) = tokio::task::spawn_blocking(move || {
            super::collect_local_repos_diff_since(
                &dir,
                &goal_owned,
                &base_map,
                &fp_map,
                base.as_deref(),
            )
        })
        .await
        {
            super::merge_changed_files(cwd, &mut files, local_files);
            if !local_summary.trim().is_empty() {
                summary.push_str(local_summary.trim());
                summary.push('\n');
            }
        }
    }
    let local_repos_changed = !files.is_empty() || !summary.trim().is_empty();

    let mut timeline_evidence = String::new();
    let mut turn_had_file_edits = false;
    if let Some(asid) = asid {
        if let Some(manager) = state.agent_runtime.manager_for_agent(agent_id).await {
            if let Ok(snapshot) = manager
                .sessions()
                .get_snapshot(&AgentSessionId(asid.to_string()))
                .await
            {
                let turn_start = snapshot
                    .timeline
                    .iter()
                    .rposition(|item| item.role == TimelineRole::User)
                    .map_or(0, |idx| idx + 1);
                let (tl_files, tl_summary) = super::extract_timeline_evidence(
                    snapshot.timeline[turn_start..].iter().map(|i| &i.part),
                );
                turn_had_file_edits = !tl_files.is_empty();
                super::merge_changed_files(cwd, &mut files, tl_files);
                timeline_evidence = tl_summary;
            }

            if local_repos_changed || turn_had_file_edits || !had_local_baseline {
                if let Ok(diffs) = manager
                    .sessions()
                    .get_vcs_diff(&AgentSessionId(asid.to_string()), "working")
                    .await
                {
                    let non_empty: Vec<_> = diffs
                        .iter()
                        .filter(|item| !item.path.trim().is_empty())
                        .collect();
                    if !non_empty.is_empty() {
                        let prev_count = files.len();
                        let vcs_files: Vec<ChangedFile> = non_empty
                            .iter()
                            .take(32)
                            .map(|item| ChangedFile {
                                path: item.path.clone(),
                                additions: item.additions,
                                deletions: item.deletions,
                            })
                            .collect();
                        super::merge_changed_files(cwd, &mut files, vcs_files);
                        if summary.is_empty() || files.len() > prev_count {
                            if !summary.is_empty() {
                                summary.push('\n');
                            }
                            summary.push_str("=== Changed files (session diff) ===\n");
                            for item in non_empty.iter().take(32) {
                                summary.push_str(&format!(
                                    "- {} (+{} -{})\n",
                                    super::normalize_changed_path(cwd, &item.path),
                                    item.additions,
                                    item.deletions
                                ));
                            }
                            let mut patches = String::new();
                            for item in non_empty {
                                if item.patch.trim().is_empty() {
                                    continue;
                                }
                                let chunk = format!("\n--- {}\n{}", item.path, item.patch);
                                if patches.len() + chunk.len() > 24000 {
                                    break;
                                }
                                patches.push_str(&chunk);
                            }
                            if !patches.is_empty() {
                                summary.push_str("\nDiff excerpt:\n");
                                summary.push_str(&patches);
                                summary.push('\n');
                            }
                        }
                    }
                }
            }
        }
    }

    if !timeline_evidence.is_empty()
        && (summary.trim().is_empty()
            || timeline_evidence.contains("tasks.")
            || timeline_evidence.contains("exec.")
            || timeline_evidence.contains("muqun"))
    {
        if !summary.is_empty() {
            summary.push('\n');
        }
        summary.push_str(timeline_evidence.trim());
        summary.push('\n');
    }

    let task_evidence = collect_task_tree_evidence(tasks, root_task_id, run_task_ref);
    if !task_evidence.is_empty() {
        if !summary.is_empty() {
            summary.push('\n');
        }
        summary.push_str(task_evidence.trim());
        summary.push('\n');
    }

    let (summary, _) = crate::mcp::reducer::redact_secrets(&summary);
    (files, summary)
}

async fn reconcile_pipeline(
    state: &AppState,
    run: &mut Run,
    tasks: &mut Vec<TaskView>,
    root: &str,
) -> Result<(), (StatusCode, Json<Value>)> {
    let mut dirty = false;
    let now = now_ms();

    // Reconcile any active on-demand Advisor consultation (runs independently so the
    // Sticky Parent keeps its warm prompt cache undisturbed).
    if let Some(adv_tid) = run.state.advisor_task_id.clone() {
        let adv_task = tasks.iter().find(|t| t.task_id == adv_tid).cloned();
        if let Some(at) = adv_task {
            if let Some((_, ref asid)) = agent_asid(&at.binding) {
                if run.state.advisor_asid.as_deref() != Some(asid.as_str()) {
                    run.state.advisor_asid = Some(asid.clone());
                    dirty = true;
                }
            }
            match at.state {
                TaskState::Done | TaskState::IdleUnconfirmed => {
                    let adv_agent = run
                        .state
                        .advisor_agent
                        .clone()
                        .or_else(|| agent_asid(&at.binding).map(|(a, _)| a))
                        .unwrap_or_default();
                    let reply = if let Some(ref asid) = run.state.advisor_asid {
                        latest_assistant_text(state, &adv_agent, asid)
                            .await
                            .or_else(|| at.summary.clone())
                            .unwrap_or_default()
                    } else {
                        at.summary.clone().unwrap_or_default()
                    };
                    let clean_summary = if reply.trim().is_empty() {
                        "Advisor completed without text summary.".to_string()
                    } else {
                        concise_excerpt(&reply, 1200)
                    };
                    run.state.advisor_summary = Some(clean_summary.clone());
                    if let Some(step) = run
                        .state
                        .steps
                        .iter_mut()
                        .rev()
                        .find(|s| s.kind == "advisor" && s.status == "running")
                    {
                        step.status = "completed".into();
                        step.detail = concise_excerpt(&clean_summary, 220);
                        step.asid = run.state.advisor_asid.clone();
                    }
                    run.state.advisor_task_id = None;
                    dirty = true;
                }
                TaskState::Failed | TaskState::Cancelled => {
                    let reason = task_failure_reason(&at);
                    if let Some(step) = run
                        .state
                        .steps
                        .iter_mut()
                        .rev()
                        .find(|s| s.kind == "advisor" && s.status == "running")
                    {
                        step.status = if at.state == TaskState::Failed {
                            "failed"
                        } else {
                            "cancelled"
                        }
                        .into();
                        if !reason.is_empty() {
                            step.detail = concise_excerpt(&reason, 220);
                        }
                    }
                    run.state.advisor_task_id = None;
                    dirty = true;
                }
                _ => {}
            }
        }
    }
    let root_task = tasks.iter().find(|t| t.task_id == root).cloned();
    let coder_root_task = root_task.as_ref().filter(|rt| {
        run.state.reviewer_task_id.as_deref() != Some(rt.task_id.as_str())
            && !is_internal_step_task(rt, &run.task_ref())
    });
    let active_coder_task = run
        .state
        .steps
        .iter()
        .rev()
        .find(|s| matches!(s.kind.as_str(), "coding" | "rework") && s.task_id.is_some())
        .and_then(|s| s.task_id.as_deref())
        .and_then(|tid| tasks.iter().find(|t| t.task_id == tid))
        .cloned()
        .or_else(|| coder_root_task.cloned());

    let mut active_coder = run.effective_coder();
    let lead_pool_len = run.lead_failover_pool().len();
    let max_failovers = if lead_pool_len == 0 {
        4
    } else {
        lead_pool_len.min(6) as u8
    };
    let auto_failover = run.auto_failover_enabled();
    let requires_mcp = run.request.reviewer.is_none() && run.request.auto_review.is_none();

    if let Some(ref ct) = active_coder_task {
        if let Some((_, ref asid)) = agent_asid(&ct.binding) {
            if run.state.coder_asid.as_deref() != Some(asid.as_str()) {
                run.state.coder_asid = Some(asid.clone());
                for step in &mut run.state.steps {
                    if step.asid.is_none()
                        && (step.kind == "coding" || step.kind == "rework")
                        && step.task_id.as_deref() == Some(ct.task_id.as_str())
                    {
                        step.asid = Some(asid.clone());
                    }
                }
                dirty = true;
            }
        }
    }
    if let Some(rt) = coder_root_task {
        if let Some((_, ref asid)) = agent_asid(&rt.binding) {
            if run.state.coder_asid.is_none() {
                run.state.coder_asid = Some(asid.clone());
                dirty = true;
            }
            for step in &mut run.state.steps {
                if step.asid.is_none()
                    && (step.kind == "coding" || step.kind == "rework")
                    && (step.task_id.is_none()
                        || step.task_id.as_deref() == Some(rt.task_id.as_str()))
                {
                    step.asid = Some(asid.clone());
                    dirty = true;
                }
            }
        }
        if let Some(first_step) = run.state.steps.first_mut() {
            if first_step.task_id.is_none() && first_step.kind == "coding" {
                first_step.task_id = Some(rt.task_id.clone());
                dirty = true;
            }
        }
    }

    if let Some(ref ct) = active_coder_task {
        if ct.state == TaskState::Failed && run.state.mao_phase == "coding" {
            let mut reason = task_failure_reason(ct);
            let quota_err = check_candidate_quota(state, &active_coder, requires_mcp)
                .await
                .err();
            let agent_wide = quota_err.as_ref().is_none_or(|(_, wide)| *wide);
            if reason.is_empty() {
                if let Some((ref q, _)) = quota_err {
                    reason = q.clone();
                }
            }
            let should_failover = auto_failover
                && run.state.failover_count < max_failovers
                && (quota_err.is_some() || is_quota_or_capacity_error(&reason));
            if should_failover {
                mark_candidate_exhausted(
                    &mut run.state.exhausted_candidates,
                    &active_coder,
                    agent_wide,
                );
                if let Some(next_coder) = select_fallback_candidate(
                    state,
                    run.lead_failover_pool(),
                    &run.state.exhausted_candidates,
                    Some(&active_coder.agent),
                    requires_mcp,
                )
                .await
                {
                    let prev_label = candidate_display(&active_coder);
                    let next_label = candidate_display(&next_coder);
                    if let Some(step) = run.state.steps.iter_mut().rev().find(|s| {
                        (s.kind == "coding" || s.kind == "rework") && s.status == "running"
                    }) {
                        step.status = "warning".into();
                        step.detail = concise_excerpt(
                            &format!("Quota/capacity failure; switching to {next_label}"),
                            220,
                        );
                    }
                    run.state.failover_count = run.state.failover_count.saturating_add(1);
                    let fo_num = run.state.failover_count;
                    let prev_asid = run.state.coder_asid.take();
                    let prev_partial = if let Some(ref pasid) = prev_asid {
                        latest_assistant_text(state, &active_coder.agent, pasid)
                            .await
                            .map(|t| concise_excerpt(&t, 900))
                    } else {
                        None
                    };
                    run.state.active_coder = Some(next_coder.clone());
                    let round = run.state.round;
                    run.state.steps.push(PipelineStep {
                        kind: "failover".into(),
                        round,
                        title: format!("Auto-switched Coder: {prev_label} → {next_label}"),
                        detail: if reason.is_empty() {
                            "Primary agent quota/rate limit reached; switched to configured fallback."
                                .into()
                        } else {
                            concise_excerpt(&reason, 220)
                        },
                        status: "warning".into(),
                        asid: None,
                        task_id: None,
                        time_ms: now,
                    });
                    let by = Requested {
                        forwarding: ForwardingContext::Unknown,
                        by: TaskPrincipal {
                            kind: PrincipalKind::Device,
                            id: run.owner.clone(),
                        },
                        origin: TaskOrigin::Device,
                        parent: Some(TaskId(root.to_string())),
                        name: None,
                        server_id: None,
                    };
                    let is_rework_round = round > 1;
                    let partial_block = prev_partial
                        .as_deref()
                        .filter(|p| !p.trim().is_empty())
                        .map(|p| format!("\n\nPrevious agent partial progress:\n{p}"))
                        .unwrap_or_default();
                    let failover_goal = if run.request.reviewer.is_some()
                        || run.request.auto_review == Some(false)
                    {
                        if is_rework_round {
                            let feedback =
                                run.state.review_summary.as_deref().unwrap_or(
                                    "Address the review findings from the previous round.",
                                );
                            let issues_block = format_findings_for_rework(&run.state.findings);
                            format!(
                                "[Shepherd Automated Rework · Round {round}/{}]\n\n\
                                 Previous agent ({prev_label}) reached a quota/rate limit during rework. \
                                 Inspect `git status` / `git diff` in the workspace so completed edits are preserved, and finish addressing all review feedback for task:\n{}{partial_block}\n\n\
                                 Review feedback:\n{feedback}{issues_block}\n\n\
                                 Fix every raised issue, re-run verification checks, and summarize your changes.",
                                run.state.max_rounds,
                                run.request.goal.trim()
                            )
                        } else {
                            format!(
                                "Previous agent ({prev_label}) reached a quota/rate limit. Inspect `git status` / `git diff` in the workspace for any partial changes already made, avoid redoing completed work, and finish the user goal:\n\n{}{partial_block}",
                                run.request.goal.trim()
                            )
                        }
                    } else {
                        run.prompt()
                    };
                    let extra_inst = (run.request.reviewer.is_some()
                        || run.request.auto_review == Some(false))
                    .then(|| pool_instruction_for(run))
                    .flatten();
                    let target_machine = next_coder
                        .machine
                        .clone()
                        .or_else(|| run.request.machine.clone());
                    let target_cwd = dispatch_cwd_for_machine(
                        state,
                        &run.request.cwd,
                        target_machine.as_deref(),
                        false,
                    );
                    let delegated = state
                        .tasks
                        .delegate_in_session(
                            state,
                            by,
                            DelegateRequest {
                                goal: failover_goal,
                                cwd: target_cwd,
                                agent_id: Some(next_coder.agent.clone()),
                                model: next_coder.model.clone(),
                                variant: next_coder.variant.clone(),
                                client_ref: Some(format!("{}:failover:{fo_num}", run.task_ref())),
                                label: Some(format!("Failover #{fo_num}")),
                                delivery: Some(Delivery::Session),
                                computer_ids: run.request.computer_ids.clone(),
                                mode: run.request.mode.clone(),
                                machine: target_machine,
                                mentions: run.request.mentions.clone(),
                                session_id: None,
                                attachments: vec![],
                            },
                            None,
                            Some(&run.request.goal),
                            run.request.auto_approve.unwrap_or(true),
                            extra_inst.as_deref(),
                        )
                        .await;
                    let step_kind = if is_rework_round { "rework" } else { "coding" };
                    let step_title = if is_rework_round {
                        format!("Rework #{round} · {}", next_coder.agent)
                    } else {
                        format!("Coding #{round} · {}", next_coder.agent)
                    };
                    match delegated {
                        Ok(task) => {
                            if let Some((_, asid)) = agent_asid(&task.binding) {
                                run.state.coder_asid = Some(asid);
                            }
                            run.state.steps.push(PipelineStep {
                                kind: step_kind.into(),
                                round,
                                title: step_title,
                                detail: if is_rework_round {
                                    run.state
                                        .review_summary
                                        .as_deref()
                                        .map(|s| concise_excerpt(s, 220))
                                        .unwrap_or_else(|| concise_excerpt(&run.request.goal, 180))
                                } else {
                                    concise_excerpt(&run.request.goal, 180)
                                },
                                status: "running".into(),
                                asid: run.state.coder_asid.clone(),
                                task_id: Some(task.task_id.clone()),
                                time_ms: now,
                            });
                            *tasks = state
                                .tasks
                                .tree(&TaskId(root.to_string()), None, 1000)
                                .await
                                .map_err(internal)?;
                            store::save_state(&state.db, run.id.clone(), run.state.clone())
                                .await
                                .map_err(internal)?;
                            return Ok(());
                        }
                        Err(error) => {
                            tracing::warn!(
                                run_id = %run.id,
                                %error,
                                "fallback coder dispatch failed"
                            );
                            run.state.mao_phase = "failed".into();
                            run.state.review_summary =
                                Some(format!("Fallback coder dispatch failed: {error}"));
                            run.state.steps.push(PipelineStep {
                                kind: step_kind.into(),
                                round,
                                title: step_title,
                                detail: error.to_string(),
                                status: "failed".into(),
                                asid: None,
                                task_id: None,
                                time_ms: now,
                            });
                            store::save_state(&state.db, run.id.clone(), run.state.clone())
                                .await
                                .map_err(internal)?;
                            return Ok(());
                        }
                    }
                }
            }

            run.state.mao_phase = "failed".into();
            if !reason.is_empty() {
                run.state.review_summary = Some(concise_excerpt(&reason, 400));
            }
            if let Some(step) = run.state.steps.last_mut() {
                if step.status == "running" {
                    step.status = "failed".into();
                }
            }
            dirty = true;
        } else if ct.state == TaskState::Cancelled && run.state.mao_phase == "coding" {
            run.state.mao_phase = "cancelled".into();
            if let Some(step) = run.state.steps.last_mut() {
                if step.status == "running" {
                    step.status = "cancelled".into();
                }
            }
            dirty = true;
        }
    }
    active_coder = run.effective_coder();

    let has_active_subtasks = tasks.iter().any(|t| {
        t.task_id != root
            && !is_internal_step_task(t, &run.task_ref())
            && matches!(
                t.state,
                TaskState::Queued | TaskState::Dispatching | TaskState::Working
            )
    });

    if run.request.auto_review == Some(false) && run.state.mao_phase == "coding" {
        let coder_settled = !has_active_subtasks
            && active_coder_task
                .as_ref()
                .is_some_and(|t| matches!(t.state, TaskState::Done | TaskState::IdleUnconfirmed));
        if coder_settled {
            if let Some(step) = run
                .state
                .steps
                .iter_mut()
                .rev()
                .find(|s| (s.kind == "coding" || s.kind == "rework") && s.status == "running")
            {
                step.status = "completed".into();
            }
            let coder_asid = run.state.coder_asid.clone();
            let coder_reply = if let Some(ref asid) = coder_asid {
                latest_assistant_text(state, &active_coder.agent, asid).await
            } else {
                None
            };
            let coder_summary = coder_reply
                .or_else(|| active_coder_task.as_ref().and_then(|t| t.summary.clone()))
                .unwrap_or_else(|| "(No summary recorded yet.)".into());
            run.state.coder_summary = Some(concise_excerpt(&coder_summary, 4000));
            let (files, _) = collect_deliverables(
                state,
                &active_coder.agent,
                coder_asid.as_deref(),
                &run.request.cwd,
                &run.request.goal,
                &coder_summary,
                run.state.base_commit.as_deref(),
                &run.state.base_commits,
                &run.state.base_worktree_fingerprints,
                tasks,
                root,
                &run.task_ref(),
            )
            .await;
            if !files.is_empty() {
                run.state.files = files;
            }
            let round = run.state.round;
            run.state.reviewed_round = round;
            run.state.mao_phase = "approved".into();
            run.state.accepted = true;
            run.state.verdict = Some("model_led".into());
            run.state.review_summary = None;
            run.state.steps.push(PipelineStep {
                kind: "verdict".into(),
                round,
                title: "Completed by Shepherd".into(),
                detail: concise_excerpt(&coder_summary, 220),
                status: "completed".into(),
                asid: coder_asid,
                task_id: root_task.as_ref().map(|t| t.task_id.clone()),
                time_ms: now,
            });
            store::save_state(&state.db, run.id.clone(), run.state.clone())
                .await
                .map_err(internal)?;
            return Ok(());
        }
    } else if let Some(mut rev_spec) = run.effective_reviewer() {
        let coder_settled = !has_active_subtasks
            && active_coder_task
                .as_ref()
                .is_some_and(|t| matches!(t.state, TaskState::Done | TaskState::IdleUnconfirmed));
        if run.state.mao_phase == "coding"
            && coder_settled
            && run.state.reviewed_round < run.state.round
        {
            if let Some(step) = run
                .state
                .steps
                .iter_mut()
                .rev()
                .find(|s| (s.kind == "coding" || s.kind == "rework") && s.status == "running")
            {
                step.status = "completed".into();
            }
            let coder_asid = run.state.coder_asid.clone();
            let coder_reply = if let Some(ref asid) = coder_asid {
                latest_assistant_text(state, &active_coder.agent, asid).await
            } else {
                None
            };
            let coder_summary = coder_reply
                .or_else(|| active_coder_task.as_ref().and_then(|t| t.summary.clone()))
                .unwrap_or_else(|| "(No summary recorded yet.)".into());
            run.state.coder_summary = Some(concise_excerpt(&coder_summary, 4000));

            let (files, diff_summary) = collect_deliverables(
                state,
                &active_coder.agent,
                coder_asid.as_deref(),
                &run.request.cwd,
                &run.request.goal,
                &coder_summary,
                run.state.base_commit.as_deref(),
                &run.state.base_commits,
                &run.state.base_worktree_fingerprints,
                tasks,
                root,
                &run.task_ref(),
            )
            .await;
            let has_child_or_peer_tasks = tasks.iter().any(|t| {
                !is_internal_step_task(t, &run.task_ref())
                    && (t.task_id != root || matches!(t.binding, TaskBinding::Peer { .. }))
            });
            let fast_path_no_edits = run.state.skip_review
                && files.is_empty()
                && run.state.files.is_empty()
                && !has_child_or_peer_tasks;
            if fast_path_no_edits
                || (files.is_empty()
                    && diff_summary.trim().is_empty()
                    && run.state.files.is_empty()
                    && !has_child_or_peer_tasks)
            {
                let round = run.state.round;
                run.state.reviewed_round = round;
                run.state.mao_phase = "approved".into();
                run.state.accepted = true;
                run.state.verdict = Some("approved".into());
                run.state.review_summary = Some(if fast_path_no_edits {
                    "Lightweight Q&A fast path; skipped independent code review.".into()
                } else {
                    "No code changes detected; skipped code review.".into()
                });
                run.state.steps.push(PipelineStep {
                    kind: "verdict".into(),
                    round,
                    title: if fast_path_no_edits {
                        "Fast path · skipped review".into()
                    } else {
                        "Skipped review (no code changes)".into()
                    },
                    detail: if fast_path_no_edits {
                        "Lightweight read-only query with no file edits; completed in 1 warm session."
                            .into()
                    } else {
                        "No workspace diff detected after coder finished; accepted directly.".into()
                    },
                    status: "completed".into(),
                    asid: coder_asid.clone(),
                    task_id: root_task.as_ref().map(|t| t.task_id.clone()),
                    time_ms: now,
                });
                store::save_state(&state.db, run.id.clone(), run.state.clone())
                    .await
                    .map_err(internal)?;
                return Ok(());
            }
            if !files.is_empty() {
                run.state.files = files;
            }

            let round = run.state.round;
            let max_rounds = run.state.max_rounds;
            let fp = super::diff_fingerprint(&run.state.files, &diff_summary);
            if round > 1 && run.state.last_diff_fingerprint.as_deref() == Some(fp.as_str()) {
                run.state.reviewed_round = round;
                run.state.mao_phase = "changes_requested".into();
                run.state.accepted = false;
                run.state.verdict = Some("changes_requested".into());
                let summary = format!(
                    "Rework round #{round} produced no new workspace changes; paused for user decision."
                );
                run.state.review_summary = Some(summary.clone());
                run.state.steps.push(PipelineStep {
                    kind: "verdict".into(),
                    round,
                    title: format!("Stagnant rework #{round} (paused)"),
                    detail: summary,
                    status: "warning".into(),
                    asid: coder_asid.clone(),
                    task_id: root_task.as_ref().map(|t| t.task_id.clone()),
                    time_ms: now,
                });
                store::save_state(&state.db, run.id.clone(), run.state.clone())
                    .await
                    .map_err(internal)?;
                return Ok(());
            }
            run.state.last_diff_fingerprint = Some(fp);
            // Proactive pre-dispatch quota / availability failover for Reviewer.
            if auto_failover && run.state.failover_count < max_failovers {
                if let Err((reason, agent_wide)) =
                    check_candidate_quota(state, &rev_spec, false).await
                {
                    mark_candidate_exhausted(
                        &mut run.state.exhausted_candidates,
                        &rev_spec,
                        agent_wide,
                    );
                    if let Some(next_rev) = select_fallback_candidate(
                        state,
                        run.lead_failover_pool(),
                        &run.state.exhausted_candidates,
                        Some(&active_coder.agent),
                        false,
                    )
                    .await
                    {
                        let prev_label = candidate_display(&rev_spec);
                        let next_label = candidate_display(&next_rev);
                        run.state.failover_count = run.state.failover_count.saturating_add(1);
                        run.state.active_reviewer = Some(next_rev.clone());
                        run.state.reviewer_asid = None;
                        run.state.steps.push(PipelineStep {
                            kind: "failover".into(),
                            round,
                            title: format!("Auto-switched Reviewer: {prev_label} → {next_label}"),
                            detail: concise_excerpt(&reason, 220),
                            status: "warning".into(),
                            asid: None,
                            task_id: None,
                            time_ms: now,
                        });
                        rev_spec = next_rev;
                    }
                }
            }
            let prompt = run.review_prompt(round, max_rounds, &coder_summary, &diff_summary);
            let by = Requested {
                forwarding: ForwardingContext::Unknown,
                by: TaskPrincipal {
                    kind: PrincipalKind::Device,
                    id: run.owner.clone(),
                },
                origin: TaskOrigin::Device,
                parent: Some(TaskId(root.to_string())),
                name: None,
                server_id: None,
            };
            let client_ref = format!("{}:review:{round}", run.task_ref());
            let rev_machine = rev_spec
                .machine
                .clone()
                .or_else(|| run.request.machine.clone());
            let rev_cwd =
                dispatch_cwd_for_machine(state, &run.request.cwd, rev_machine.as_deref(), true);
            let mut delegated = state
                .tasks
                .delegate_in_session(
                    state,
                    by.clone(),
                    DelegateRequest {
                        goal: prompt.clone(),
                        cwd: rev_cwd.clone(),
                        agent_id: Some(rev_spec.agent.clone()),
                        model: rev_spec.model.clone(),
                        variant: rev_spec.variant.clone(),
                        client_ref: Some(client_ref.clone()),
                        label: Some(format!("Review #{round}")),
                        delivery: Some(Delivery::Session),
                        computer_ids: run.request.computer_ids.clone(),
                        mode: None,
                        machine: rev_machine.clone(),
                        mentions: run.request.mentions.clone(),
                        session_id: None,
                        attachments: vec![],
                    },
                    run.state.reviewer_asid.as_deref(),
                    Some(&format!("Shepherd Code Review #{round}")),
                    run.request.auto_approve.unwrap_or(true),
                    None,
                )
                .await;
            if delegated.is_err() && run.state.reviewer_asid.is_some() {
                // Previous reviewer session may have expired or disappeared across a
                // Gateway restart; retry cleanly in a fresh reviewer session.
                run.state.reviewer_asid = None;
                delegated = state
                    .tasks
                    .delegate_in_session(
                        state,
                        by.clone(),
                        DelegateRequest {
                            goal: prompt.clone(),
                            cwd: rev_cwd,
                            agent_id: Some(rev_spec.agent.clone()),
                            model: rev_spec.model.clone(),
                            variant: rev_spec.variant.clone(),
                            client_ref: Some(format!("{client_ref}:fresh")),
                            label: Some(format!("Review #{round}")),
                            delivery: Some(Delivery::Session),
                            computer_ids: run.request.computer_ids.clone(),
                            mode: None,
                            machine: rev_machine,
                            mentions: run.request.mentions.clone(),
                            session_id: None,
                            attachments: vec![],
                        },
                        None,
                        Some(&format!("Shepherd Code Review #{round}")),
                        run.request.auto_approve.unwrap_or(true),
                        None,
                    )
                    .await;
            }
            if let Err(ref err) = delegated {
                let err_msg = err.to_string();
                if auto_failover && run.state.failover_count < max_failovers {
                    mark_candidate_exhausted(&mut run.state.exhausted_candidates, &rev_spec, true);
                    if let Some(next_rev) = select_fallback_candidate(
                        state,
                        run.lead_failover_pool(),
                        &run.state.exhausted_candidates,
                        Some(&active_coder.agent),
                        false,
                    )
                    .await
                    {
                        let prev_label = candidate_display(&rev_spec);
                        let next_label = candidate_display(&next_rev);
                        run.state.failover_count = run.state.failover_count.saturating_add(1);
                        let fo_num = run.state.failover_count;
                        run.state.active_reviewer = Some(next_rev.clone());
                        run.state.reviewer_asid = None;
                        run.state.steps.push(PipelineStep {
                            kind: "failover".into(),
                            round,
                            title: format!("Auto-switched Reviewer: {prev_label} → {next_label}"),
                            detail: concise_excerpt(&err_msg, 220),
                            status: "warning".into(),
                            asid: None,
                            task_id: None,
                            time_ms: now,
                        });
                        rev_spec = next_rev;
                        let fo_machine = rev_spec
                            .machine
                            .clone()
                            .or_else(|| run.request.machine.clone());
                        let fo_cwd = dispatch_cwd_for_machine(
                            state,
                            &run.request.cwd,
                            fo_machine.as_deref(),
                            true,
                        );
                        delegated = state
                            .tasks
                            .delegate_in_session(
                                state,
                                by,
                                DelegateRequest {
                                    goal: prompt,
                                    cwd: fo_cwd,
                                    agent_id: Some(rev_spec.agent.clone()),
                                    model: rev_spec.model.clone(),
                                    variant: rev_spec.variant.clone(),
                                    client_ref: Some(format!(
                                        "{}:review:{round}:fo:{fo_num}",
                                        run.task_ref()
                                    )),
                                    label: Some(format!("Review #{round}")),
                                    delivery: Some(Delivery::Session),
                                    computer_ids: run.request.computer_ids.clone(),
                                    mode: None,
                                    machine: fo_machine,
                                    mentions: run.request.mentions.clone(),
                                    session_id: None,
                                    attachments: vec![],
                                },
                                None,
                                Some(&format!("Shepherd Code Review #{round}")),
                                run.request.auto_approve.unwrap_or(true),
                                None,
                            )
                            .await;
                    }
                }
            }

            run.state.reviewed_round = round;
            run.state.mao_phase = "reviewing".into();
            match delegated {
                Ok(task) => {
                    if let Some((_, asid)) = agent_asid(&task.binding) {
                        run.state.reviewer_asid = Some(asid);
                    }
                    link_child_session(
                        state,
                        run.state.coder_asid.as_deref(),
                        &rev_spec.agent,
                        run.state.reviewer_asid.as_deref(),
                        Some(&task.task_id),
                    )
                    .await;
                    run.state.reviewer_task_id = Some(task.task_id.clone());
                    run.state.steps.push(PipelineStep {
                        kind: "review".into(),
                        round,
                        title: format!("Code review #{round} · {}", rev_spec.agent),
                        detail: if diff_summary.trim().is_empty() {
                            "Reviewing workspace implementation…".into()
                        } else {
                            concise_excerpt(&diff_summary, 220)
                        },
                        status: "running".into(),
                        asid: run.state.reviewer_asid.clone(),
                        task_id: Some(task.task_id.clone()),
                        time_ms: now,
                    });
                    *tasks = state
                        .tasks
                        .tree(&TaskId(root.to_string()), None, 1000)
                        .await
                        .map_err(internal)?;
                }
                Err(error) => {
                    tracing::warn!(run_id = %run.id, %error, "failed to dispatch reviewer");
                    run.state.mao_phase = "failed".into();
                    run.state.review_summary = Some(format!("Reviewer dispatch failed: {error}"));
                    run.state.steps.push(PipelineStep {
                        kind: "review".into(),
                        round,
                        title: format!("Code review #{round} · {}", rev_spec.agent),
                        detail: error.to_string(),
                        status: "failed".into(),
                        asid: None,
                        task_id: None,
                        time_ms: now,
                    });
                }
            }
            dirty = true;
        } else if run.state.mao_phase == "reviewing" {
            let rev_task = run
                .state
                .reviewer_task_id
                .as_deref()
                .and_then(|tid| tasks.iter().find(|t| t.task_id == tid))
                .cloned();
            if let Some(ref rt) = rev_task {
                if let Some((_, asid)) = agent_asid(&rt.binding) {
                    if run.state.reviewer_asid.as_deref() != Some(asid.as_str()) {
                        run.state.reviewer_asid = Some(asid);
                        dirty = true;
                    }
                }
                match rt.state {
                    TaskState::Done | TaskState::IdleUnconfirmed => {
                        let reply = if let Some(ref rev_asid) = run.state.reviewer_asid {
                            latest_assistant_text(state, &rev_spec.agent, rev_asid)
                                .await
                                .or_else(|| rt.summary.clone())
                                .unwrap_or_default()
                        } else {
                            rt.summary.clone().unwrap_or_default()
                        };
                        let (verdict, excerpt) = parse_verdict(&reply);
                        run.state.review_summary = Some(excerpt.clone());
                        run.state.verdict = Some(verdict.into());
                        run.state.findings = super::parse_findings(&reply);
                        let round = run.state.round;
                        if let Some(step) = run
                            .state
                            .steps
                            .iter_mut()
                            .rev()
                            .find(|s| s.kind == "review" && s.round == round)
                        {
                            step.status = if verdict == "approved" {
                                "completed".into()
                            } else {
                                "warning".into()
                            };
                            step.detail = concise_excerpt(&excerpt, 220);
                        }

                        if verdict == "approved" {
                            run.state.mao_phase = "approved".into();
                            run.state.accepted = true;
                            run.state.steps.push(PipelineStep {
                                kind: "verdict".into(),
                                round,
                                title: format!("Review approved #{round}"),
                                detail: if excerpt.is_empty() {
                                    "MAO_VERDICT: APPROVED".into()
                                } else {
                                    excerpt
                                },
                                status: "completed".into(),
                                asid: run.state.reviewer_asid.clone(),
                                task_id: Some(rt.task_id.clone()),
                                time_ms: now,
                            });
                        } else if run.auto_review_enabled() && round < run.state.max_rounds {
                            let next_round = round + 1;
                            run.state.round = next_round;
                            run.state.mao_phase = "coding".into();
                            let issues_block = format_findings_for_rework(&run.state.findings);
                            let rework_goal = format!(
                                "[Shepherd Automated Rework · Round {next_round}/{}]\n\n\
                                 Reviewer ({}) requested changes for task:\n{}\n\n\
                                 Review feedback:\n{excerpt}{issues_block}\n\n\
                                 Fix every raised issue, re-run verification checks, and summarize your changes.",
                                run.state.max_rounds, rev_spec.agent, run.request.goal
                            );
                            let by = Requested {
                                forwarding: ForwardingContext::Unknown,
                                by: TaskPrincipal {
                                    kind: PrincipalKind::Device,
                                    id: run.owner.clone(),
                                },
                                origin: TaskOrigin::Device,
                                parent: Some(TaskId(root.to_string())),
                                name: None,
                                server_id: None,
                            };
                            let delegated = state
                                .tasks
                                .delegate_in_session(
                                    state,
                                    by,
                                    DelegateRequest {
                                        goal: rework_goal,
                                        cwd: Some(run.request.cwd.clone()),
                                        agent_id: Some(active_coder.agent.clone()),
                                        model: active_coder.model.clone(),
                                        variant: active_coder.variant.clone(),
                                        client_ref: Some(format!(
                                            "{}:rework:{next_round}",
                                            run.task_ref()
                                        )),
                                        label: Some(format!("Rework #{next_round}")),
                                        delivery: Some(Delivery::Session),
                                        computer_ids: run.request.computer_ids.clone(),
                                        mode: run.request.mode.clone(),
                                        machine: active_coder
                                            .machine
                                            .clone()
                                            .or_else(|| run.request.machine.clone()),
                                        mentions: run.request.mentions.clone(),
                                        session_id: None,
                                        attachments: vec![],
                                    },
                                    run.state.coder_asid.as_deref(),
                                    Some(&format!("Shepherd Rework #{next_round}")),
                                    run.request.auto_approve.unwrap_or(true),
                                    None,
                                )
                                .await;
                            let rework_tid = delegated.as_ref().ok().map(|t| t.task_id.clone());
                            let rework_detail = match &delegated {
                                Ok(_) => concise_excerpt(&excerpt, 220),
                                Err(err) => {
                                    tracing::warn!(
                                        run_id = %run.id,
                                        round = next_round,
                                        %err,
                                        "failed to dispatch automated rework"
                                    );
                                    concise_excerpt(&format!("Rework dispatch failed: {err}"), 220)
                                }
                            };
                            run.state.steps.push(PipelineStep {
                                kind: "rework".into(),
                                round: next_round,
                                title: format!("Rework #{next_round} · {}", active_coder.agent),
                                detail: rework_detail,
                                status: if delegated.is_ok() {
                                    "running".into()
                                } else {
                                    "failed".into()
                                },
                                asid: run.state.coder_asid.clone(),
                                task_id: rework_tid,
                                time_ms: now,
                            });
                            if delegated.is_err() {
                                run.state.mao_phase = "changes_requested".into();
                            } else {
                                *tasks = state
                                    .tasks
                                    .tree(&TaskId(root.to_string()), None, 1000)
                                    .await
                                    .map_err(internal)?;
                            }
                        } else {
                            run.state.mao_phase = "changes_requested".into();
                            run.state.steps.push(PipelineStep {
                                kind: "verdict".into(),
                                round,
                                title: format!(
                                    "Changes requested ({round}/{})",
                                    run.state.max_rounds
                                ),
                                detail: concise_excerpt(&excerpt, 220),
                                status: "warning".into(),
                                asid: run.state.reviewer_asid.clone(),
                                task_id: Some(rt.task_id.clone()),
                                time_ms: now,
                            });
                        }
                        dirty = true;
                    }
                    TaskState::Failed => {
                        let round = run.state.round;
                        let mut reason = task_failure_reason(rt);
                        let quota_err = check_candidate_quota(state, &rev_spec, false).await.err();
                        let agent_wide = quota_err.as_ref().is_none_or(|(_, wide)| *wide);
                        if reason.is_empty() {
                            if let Some((ref q, _)) = quota_err {
                                reason = q.clone();
                            }
                        }
                        let should_failover = auto_failover
                            && run.state.failover_count < max_failovers
                            && (quota_err.is_some() || is_quota_or_capacity_error(&reason));
                        if should_failover {
                            mark_candidate_exhausted(
                                &mut run.state.exhausted_candidates,
                                &rev_spec,
                                agent_wide,
                            );
                            if let Some(next_rev) = select_fallback_candidate(
                                state,
                                run.lead_failover_pool(),
                                &run.state.exhausted_candidates,
                                Some(&active_coder.agent),
                                false,
                            )
                            .await
                            {
                                let prev_label = candidate_display(&rev_spec);
                                let next_label = candidate_display(&next_rev);
                                if let Some(step) = run
                                    .state
                                    .steps
                                    .iter_mut()
                                    .rev()
                                    .find(|s| s.kind == "review" && s.status == "running")
                                {
                                    step.status = "warning".into();
                                    step.detail = concise_excerpt(
                                        &format!(
                                            "Quota/capacity failure; switching to {next_label}"
                                        ),
                                        220,
                                    );
                                }
                                run.state.failover_count =
                                    run.state.failover_count.saturating_add(1);
                                let fo_num = run.state.failover_count;
                                run.state.active_reviewer = Some(next_rev.clone());
                                run.state.reviewer_asid = None;
                                run.state.steps.push(PipelineStep {
                                    kind: "failover".into(),
                                    round,
                                    title: format!(
                                        "Auto-switched Reviewer: {prev_label} → {next_label}"
                                    ),
                                    detail: if reason.is_empty() {
                                        "Reviewer quota/rate limit reached; switched to configured fallback."
                                            .into()
                                    } else {
                                        concise_excerpt(&reason, 220)
                                    },
                                    status: "warning".into(),
                                    asid: None,
                                    task_id: None,
                                    time_ms: now,
                                });
                                let coder_summary = run
                                    .state
                                    .coder_summary
                                    .clone()
                                    .unwrap_or_else(|| "(See changed workspace files.)".into());
                                let (_, diff_summary) = collect_deliverables(
                                    state,
                                    &active_coder.agent,
                                    run.state.coder_asid.as_deref(),
                                    &run.request.cwd,
                                    &run.request.goal,
                                    &coder_summary,
                                    run.state.base_commit.as_deref(),
                                    &run.state.base_commits,
                                    &run.state.base_worktree_fingerprints,
                                    tasks,
                                    root,
                                    &run.task_ref(),
                                )
                                .await;
                                let prompt = run.review_prompt(
                                    round,
                                    run.state.max_rounds,
                                    &coder_summary,
                                    &diff_summary,
                                );
                                let by = Requested {
                                    forwarding: ForwardingContext::Unknown,
                                    by: TaskPrincipal {
                                        kind: PrincipalKind::Device,
                                        id: run.owner.clone(),
                                    },
                                    origin: TaskOrigin::Device,
                                    parent: Some(TaskId(root.to_string())),
                                    name: None,
                                    server_id: None,
                                };
                                let fo_machine = next_rev
                                    .machine
                                    .clone()
                                    .or_else(|| run.request.machine.clone());
                                let fo_cwd = dispatch_cwd_for_machine(
                                    state,
                                    &run.request.cwd,
                                    fo_machine.as_deref(),
                                    true,
                                );
                                let delegated = state
                                    .tasks
                                    .delegate_in_session(
                                        state,
                                        by,
                                        DelegateRequest {
                                            goal: prompt,
                                            cwd: fo_cwd,
                                            agent_id: Some(next_rev.agent.clone()),
                                            model: next_rev.model.clone(),
                                            variant: next_rev.variant.clone(),
                                            client_ref: Some(format!(
                                                "{}:review:{round}:fo:{fo_num}",
                                                run.task_ref()
                                            )),
                                            label: Some(format!("Review #{round}")),
                                            delivery: Some(Delivery::Session),
                                            computer_ids: run.request.computer_ids.clone(),
                                            mode: None,
                                            machine: fo_machine,
                                            mentions: run.request.mentions.clone(),
                                            session_id: None,
                                            attachments: vec![],
                                        },
                                        None,
                                        Some(&format!("Shepherd Code Review #{round}")),
                                        run.request.auto_approve.unwrap_or(true),
                                        None,
                                    )
                                    .await;
                                match delegated {
                                    Ok(task) => {
                                        if let Some((_, asid)) = agent_asid(&task.binding) {
                                            run.state.reviewer_asid = Some(asid);
                                        }
                                        run.state.reviewer_task_id = Some(task.task_id.clone());
                                        run.state.steps.push(PipelineStep {
                                            kind: "review".into(),
                                            round,
                                            title: format!(
                                                "Code review #{round} · {}",
                                                next_rev.agent
                                            ),
                                            detail: if diff_summary.trim().is_empty() {
                                                "Reviewing workspace implementation…".into()
                                            } else {
                                                concise_excerpt(&diff_summary, 220)
                                            },
                                            status: "running".into(),
                                            asid: run.state.reviewer_asid.clone(),
                                            task_id: Some(task.task_id.clone()),
                                            time_ms: now,
                                        });
                                        *tasks = state
                                            .tasks
                                            .tree(&TaskId(root.to_string()), None, 1000)
                                            .await
                                            .map_err(internal)?;
                                        store::save_state(
                                            &state.db,
                                            run.id.clone(),
                                            run.state.clone(),
                                        )
                                        .await
                                        .map_err(internal)?;
                                        return Ok(());
                                    }
                                    Err(error) => {
                                        run.state.mao_phase = "failed".into();
                                        run.state.review_summary = Some(format!(
                                            "Fallback reviewer dispatch failed: {error}"
                                        ));
                                        store::save_state(
                                            &state.db,
                                            run.id.clone(),
                                            run.state.clone(),
                                        )
                                        .await
                                        .map_err(internal)?;
                                        return Ok(());
                                    }
                                }
                            }
                        }
                        run.state.mao_phase = "failed".into();
                        run.state.review_summary = if reason.is_empty() {
                            rt.summary.clone()
                        } else {
                            Some(concise_excerpt(&reason, 400))
                        };
                        if let Some(step) = run
                            .state
                            .steps
                            .iter_mut()
                            .rev()
                            .find(|s| s.kind == "review" && s.status == "running")
                        {
                            step.status = "failed".into();
                        }
                        dirty = true;
                    }
                    TaskState::Cancelled => {
                        run.state.mao_phase = "cancelled".into();
                        dirty = true;
                    }
                    _ => {}
                }
            }
        }
    }

    if dirty {
        store::save_state(&state.db, run.id.clone(), run.state.clone())
            .await
            .map_err(internal)?;
    }
    Ok(())
}

/// The task tree is evidence of execution, never an automatic quality verdict
/// unless the configured Reviewer explicitly approved the changes.
async fn view(state: &AppState, run: Run) -> ApiResult<Json<Value>> {
    let mut run = store::recover(&state.db, run).await.map_err(internal)?;
    let eff_coder = run.effective_coder();
    let eff_reviewer = run.effective_reviewer();
    let candidates = run
        .state
        .route_decision
        .as_ref()
        .map(|d| d.candidates.clone())
        .unwrap_or_default();
    let Some(root) = run.task_id.clone() else {
        return Ok(Json(json!({
            "run": run,
            "phase": "dispatch_unconfirmed",
            "mao_phase": run.state.mao_phase,
            "round": run.state.round,
            "max_review_rounds": run.state.max_rounds,
            "auto_failover": run.auto_failover_enabled(),
            "auto_review": run.auto_review_enabled(),
            "failover_count": run.state.failover_count,
            "skip_review": run.state.skip_review,
            "shepherd_pool": run.request.shepherd_pool,
            "agent_pool": run.request.agent_pool,
            "route_decision": run.state.route_decision,
            "candidate_statuses": candidates,
            "worker_statuses": run.state.worker_statuses,
            "exhausted_candidates": run.state.exhausted_candidates,
            "coder": {
                "agent": eff_coder.agent,
                "model": eff_coder.model,
                "variant": eff_coder.variant,
                "machine": eff_coder.machine,
                "asid": run.state.coder_asid,
            },
            "reviewer": eff_reviewer.as_ref().map(|r| json!({
                "agent": r.agent,
                "model": r.model,
                "variant": r.variant,
                "machine": r.machine,
                "asid": run.state.reviewer_asid,
            })),
            "advisor": {
                "agent": run.state.advisor_agent,
                "asid": run.state.advisor_asid,
                "task_id": run.state.advisor_task_id,
                "summary": run.state.advisor_summary,
                "running": run.state.advisor_task_id.is_some(),
            },
            "subtasks": [],
            "deliverables": {
                "files": run.state.files,
                "total_additions": 0,
                "total_deletions": 0,
                "coder_summary": run.state.coder_summary,
                "review_summary": run.state.review_summary,
                "verdict": run.state.verdict,
                "findings": run.state.findings,
            },
            "quality_gates": run.state.quality_gates(),
            "steps": run.state.steps,
            "tasks": [],
            "accepted": false
        })));
    };
    let lock = reconcile_lock(&run.id);
    let _guard = lock.lock().await;
    if let Ok(Some(fresh)) = store::read(&state.db, run.id.clone()).await {
        run = fresh;
    }
    let root = run.task_id.clone().unwrap_or(root);
    let mut tasks = load_orchestration_tasks(state, &run, &root)
        .await
        .map_err(internal)?;
    reconcile_pipeline(state, &mut run, &mut tasks, &root).await?;
    drop(_guard);
    let eff_coder = run.effective_coder();
    let eff_reviewer = run.effective_reviewer();
    let candidates = run
        .state
        .route_decision
        .as_ref()
        .map(|d| d.candidates.clone())
        .unwrap_or_default();
    let subtasks = extract_subtasks_view(&tasks, &root, &run.task_ref());

    let phase = if run.state.accepted {
        "completed"
    } else if run.state.mao_phase == "cancelled" {
        "cancelled"
    } else if matches!(run.state.mao_phase.as_str(), "changes_requested" | "failed") {
        "needs_attention"
    } else if tasks.is_empty() {
        "unavailable"
    } else if tasks.len() == 1000 {
        "incomplete_observation"
    } else if tasks.iter().any(|t| {
        matches!(
            t.state,
            TaskState::Queued | TaskState::Dispatching | TaskState::Working
        )
    }) {
        "working"
    } else if tasks.iter().any(|t| t.state == TaskState::Waiting) {
        "waiting"
    } else if tasks
        .iter()
        .any(|t| matches!(t.state, TaskState::Failed | TaskState::Cancelled))
    {
        "needs_attention"
    } else {
        "awaiting_review"
    };
    let truncated = tasks.len() == 1000;
    let total_additions: usize = run.state.files.iter().map(|f| f.additions).sum();
    let total_deletions: usize = run.state.files.iter().map(|f| f.deletions).sum();

    Ok(Json(json!({
        "run": run,
        "phase": phase,
        "mao_phase": run.state.mao_phase,
        "round": run.state.round,
        "max_review_rounds": run.state.max_rounds,
        "auto_failover": run.auto_failover_enabled(),
        "auto_review": run.auto_review_enabled(),
        "failover_count": run.state.failover_count,
        "skip_review": run.state.skip_review,
        "shepherd_pool": run.request.shepherd_pool,
        "agent_pool": run.request.agent_pool,
        "route_decision": run.state.route_decision,
        "candidate_statuses": candidates,
        "worker_statuses": run.state.worker_statuses,
        "exhausted_candidates": run.state.exhausted_candidates,
        "coder": {
            "agent": eff_coder.agent,
            "model": eff_coder.model,
            "variant": eff_coder.variant,
            "machine": eff_coder.machine,
            "asid": run.state.coder_asid,
        },
        "reviewer": eff_reviewer.as_ref().map(|r| json!({
            "agent": r.agent,
            "model": r.model,
            "variant": r.variant,
            "machine": r.machine,
            "asid": run.state.reviewer_asid,
        })),
        "advisor": {
            "agent": run.state.advisor_agent,
            "asid": run.state.advisor_asid,
            "task_id": run.state.advisor_task_id,
            "summary": run.state.advisor_summary,
            "running": run.state.advisor_task_id.is_some(),
        },
        "subtasks": subtasks,
        "deliverables": {
            "files": run.state.files,
            "total_additions": total_additions,
            "total_deletions": total_deletions,
            "coder_summary": run.state.coder_summary,
            "review_summary": run.state.review_summary,
            "verdict": run.state.verdict,
            "findings": run.state.findings,
        },
        "quality_gates": run.state.quality_gates(),
        "steps": run.state.steps,
        "tasks": tasks,
        "truncated": truncated,
        "accepted": run.state.accepted,
    })))
}

async fn start(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<Start>, axum::extract::rejection::JsonRejection>,
) -> ApiResult<Json<Value>> {
    let owner = require_device(&state, &headers)?;
    let Json(request) = body.map_err(|_| {
        api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Invalid orchestration request",
        )
    })?;
    use crate::tasks::service::{task_directory, valid_goal, valid_name};
    let reviewer_valid = request.reviewer.as_ref().is_none_or(|rev| {
        valid_name(&rev.agent)
            && rev.model.as_deref().is_none_or(valid_name)
            && rev.variant.as_deref().is_none_or(valid_name)
            && rev.machine.as_deref().is_none_or(valid_name)
    });
    let valid_pool_slice = |slice: &[ReviewerSpec]| {
        slice.len() <= 12
            && slice.iter().all(|item| {
                valid_name(&item.agent)
                    && item.model.as_deref().is_none_or(valid_name)
                    && item.variant.as_deref().is_none_or(valid_name)
                    && item.machine.as_deref().is_none_or(valid_name)
            })
    };
    let pool_valid =
        valid_pool_slice(&request.shepherd_pool) && valid_pool_slice(&request.agent_pool);
    let rounds_valid = request
        .max_review_rounds
        .is_none_or(|rounds| (1..=5).contains(&rounds));
    if !valid_goal(&request.goal)
        || request.goal.len() > 24 * 1024
        || !valid_name(&request.client_ref)
        || !valid_name(&request.coordinator)
        || request.model.as_deref().is_some_and(|v| !valid_name(v))
        || request.variant.as_deref().is_some_and(|v| !valid_name(v))
        || request.asid.as_deref().is_some_and(|v| !valid_name(v))
        || request.mode.as_deref().is_some_and(|v| !valid_name(v))
        || !reviewer_valid
        || !pool_valid
        || !rounds_valid
    {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Supply a goal, client_ref and coordinator; goal maximum is 24 KiB",
        ));
    }
    // Replay is a read, even when the original workspace or agent is gone.
    if let Some(existing) = store::by_ref(&state.db, owner.clone(), request.client_ref.clone())
        .await
        .map_err(internal)?
    {
        return repeated(&state, existing, request).await;
    }
    let expanded =
        crate::agents::directories::expand_directory_param(Some(&request.cwd)).unwrap_or_default();
    let cwd = task_directory(&expanded)
        .map_err(|_| {
            api_error(
                StatusCode::BAD_REQUEST,
                "invalid_directory",
                "An existing absolute working directory is required",
            )
        })?
        .to_string_lossy()
        .into_owned();
    let requires_mcp = request.reviewer.is_none() && request.auto_review.is_none();
    let lead_pool = if !request.shepherd_pool.is_empty() {
        &request.shepherd_pool
    } else {
        &request.agent_pool
    };
    let auto_failover = request
        .auto_failover
        .unwrap_or(!request.shepherd_pool.is_empty() || !request.agent_pool.is_empty());
    let start_max_failovers = if lead_pool.is_empty() {
        4usize
    } else {
        lead_pool.len().min(6)
    };
    let primary_coder = ReviewerSpec {
        agent: request.coordinator.clone(),
        model: request.model.clone(),
        variant: request.variant.clone(),
        machine: request.machine.clone(),
    };
    // Probe existing session timestamp for Sticky-Parent warm-cache affinity.
    let mut session_updated_ms: Option<u64> = None;
    let mut original_coder_title: Option<String> = None;
    if let Some(asid) = request.asid.as_deref() {
        if let Some(manager) = state
            .agent_runtime
            .manager_for_agent(&primary_coder.agent)
            .await
        {
            if let Ok(info) = manager.sessions().get_session(asid).await {
                session_updated_ms = Some(info.updated_ms);
                let existing_title = info.title.trim();
                if !existing_title.is_empty()
                    && existing_title != asid
                    && !existing_title.starts_with("[Shepherd ")
                    && !existing_title.starts_with("[MAO ")
                {
                    original_coder_title = Some(existing_title.to_string());
                }
            }
        }
    }

    // Run 2-layer Signal-Cascade Router (0ms hard signals + warm cache affinity + optional fail-open System 1).
    let (chosen_coder, decision) = super::router::decide_route(
        &state,
        &request,
        &primary_coder,
        session_updated_ms,
        now_ms(),
        &[],
        requires_mcp,
    )
    .await;

    let mut effective_coder = chosen_coder.clone();
    let switched = candidate_key(&effective_coder) != candidate_key(&primary_coder);
    let effective_asid = if switched { None } else { request.asid.clone() };
    let primary_candidate_status = decision
        .candidates
        .iter()
        .find(|c| candidate_key(&c.spec) == candidate_key(&primary_coder))
        .or_else(|| {
            decision
                .candidates
                .iter()
                .find(|c| c.spec.agent.eq_ignore_ascii_case(&primary_coder.agent))
        });
    let primary_was_healthy = primary_candidate_status.is_some_and(|c| c.health == "healthy");

    let pre_failover: Option<(ReviewerSpec, ReviewerSpec, String, bool)> =
        if switched && !primary_was_healthy {
            let reason = primary_candidate_status
                .and_then(|c| c.reason.clone())
                .unwrap_or_else(|| decision.reason.clone());
            Some((primary_coder.clone(), effective_coder.clone(), reason, true))
        } else {
            None
        };

    // If we stayed on primary and it targets this computer, verify coordinator is connected.
    let coder_target_machine = effective_coder
        .machine
        .clone()
        .or_else(|| request.machine.clone());
    if !switched && is_self_machine(&state, coder_target_machine.as_deref()) {
        let manager = state
            .agent_runtime
            .request_manager_for_agent(&effective_coder.agent)
            .await;
        if manager.is_none()
            || (requires_mcp
                && (!crate::mcp::inject::enabled(&state.config)
                    || manager
                        .as_ref()
                        .is_none_or(|m| !m.agent().adds_mcp_servers())))
        {
            return Err(api_error(
                StatusCode::CONFLICT,
                "coordinator_unavailable",
                if requires_mcp {
                    "Coordinator requires a connected native agent with Muqun MCP tools"
                } else {
                    "Coordinator agent is not connected"
                },
            ));
        }
    }

    if let Some(asid) = effective_asid.as_deref() {
        let manager = state
            .agent_runtime
            .manager_for_agent(&effective_coder.agent)
            .await
            .ok_or_else(|| {
                api_error(
                    StatusCode::CONFLICT,
                    "coordinator_unavailable",
                    "Coordinator agent is not connected",
                )
            })?;
        let info = manager.sessions().get_session(asid).await.map_err(|_| {
            api_error(
                StatusCode::CONFLICT,
                "coordinator_unavailable",
                "The current agent session is unavailable",
            )
        })?;
        if info.status != crate::agents::AgentSessionStatus::Idle {
            return Err(api_error(
                StatusCode::CONFLICT,
                "coordinator_unavailable",
                "Wait for the current session to become idle",
            ));
        }
        if original_coder_title.is_none() {
            let existing_title = info.title.trim();
            if !existing_title.is_empty()
                && existing_title != asid
                && !existing_title.starts_with("[Shepherd ")
                && !existing_title.starts_with("[MAO ")
            {
                original_coder_title = Some(existing_title.to_string());
            }
        }
    }
    let already_briefed = match effective_asid.as_deref() {
        Some(asid) => store::session_has_run(&state.db, asid)
            .await
            .unwrap_or(false),
        None => false,
    };
    let (mut run, fresh) = store::reserve(&state.db, owner.clone(), request.clone())
        .await
        .map_err(internal)?;
    if !fresh {
        return repeated(&state, run, request).await;
    }
    if original_coder_title.is_some() {
        run.state.original_coder_title = original_coder_title;
    }
    run.state.route_decision = Some(decision.clone());
    run.state.skip_review = decision.skip_review;
    if let Some((from_spec, to_spec, reason, agent_wide)) = pre_failover {
        mark_candidate_exhausted(&mut run.state.exhausted_candidates, &from_spec, agent_wide);
        run.state.active_coder = Some(to_spec.clone());
        run.state.coder_asid = None;
        run.state.failover_count = 1;
        if let Some(first) = run.state.steps.first_mut() {
            first.title = format!("Coding #1 · {}", to_spec.agent);
            first.asid = None;
        }
        run.state.steps.insert(
            0,
            PipelineStep {
                kind: "failover".into(),
                round: 1,
                title: format!(
                    "Auto-switched Coder: {} → {}",
                    candidate_display(&from_spec),
                    candidate_display(&to_spec)
                ),
                detail: concise_excerpt(&reason, 220),
                status: "warning".into(),
                asid: None,
                task_id: None,
                time_ms: now_ms(),
            },
        );
    } else if switched {
        run.state.active_coder = Some(effective_coder.clone());
        run.state.coder_asid = None;
        if let Some(first) = run.state.steps.first_mut() {
            first.title = format!("Coding #1 · {}", effective_coder.agent);
            first.asid = None;
        }
        run.state.steps.insert(
            0,
            PipelineStep {
                kind: "route".into(),
                round: 1,
                title: format!(
                    "System-1 routed: {} → {}",
                    candidate_display(&primary_coder),
                    candidate_display(&effective_coder)
                ),
                detail: concise_excerpt(&decision.reason, 220),
                status: "completed".into(),
                asid: None,
                task_id: None,
                time_ms: now_ms(),
            },
        );
    }
    let by = Requested {
        forwarding: ForwardingContext::Unknown,
        by: TaskPrincipal {
            kind: PrincipalKind::Device,
            id: owner,
        },
        origin: TaskOrigin::Device,
        parent: None,
        name: None,
        server_id: None,
    };
    let dispatch_goal = if run.request.reviewer.is_some() || run.request.auto_review == Some(false)
    {
        run.coding_prompt()
    } else {
        run.prompt()
    };
    // Resolve linked computers so the Lead Coordinator can start remote sessions / commands across the fleet.
    let mut resolved_mentions = request.mentions.clone();
    let mut online_peer_names: Vec<String> = Vec::new();
    if let Ok(peers) = state.peers.list().await {
        let now = now_ms();
        for peer in peers {
            if request.computer_ids.is_empty()
                && state.peers.reachability(&peer, now) != Some(false)
            {
                online_peer_names.push(format!("{}(machine={})", peer.name, peer.server_id));
            }
            if request
                .computer_ids
                .iter()
                .any(|cid| cid == &peer.server_id || cid == &peer.peer_id || cid == &peer.name)
                && !resolved_mentions
                    .iter()
                    .any(|m| m.eq_ignore_ascii_case(&peer.name))
            {
                resolved_mentions.push(peer.name);
            }
        }
    }
    let worker_statuses = super::router::probe_worker_pool(&state, &run.request).await;
    run.state.worker_statuses = worker_statuses.clone();
    // Deliver a compact Turn-1 Shepherd Lead briefing with live Worker Pool quota %
    // and `tasks.send` stateful worker communication instructions (never re-injected on warm follow-ups).
    let extra_pool_inst = if !already_briefed
        && !decision.skip_review
        && (run.request.reviewer.is_some() || run.request.auto_review == Some(false))
        && (!run.request.agent_pool.is_empty()
            || !run.request.shepherd_pool.is_empty()
            || worker_statuses.len() >= 2
            || !online_peer_names.is_empty())
    {
        let inst = super::router::format_shepherd_lead_instruction(
            &worker_statuses,
            run.effective_reviewer().as_ref(),
            &online_peer_names,
        );
        (!inst.is_empty()).then_some(inst)
    } else {
        None
    };
    let start_auto_approve = request.auto_approve.unwrap_or(true);
    let dispatch_cwd =
        dispatch_cwd_for_machine(&state, &cwd, coder_target_machine.as_deref(), false);
    let mut delegated = state
        .tasks
        .delegate_in_session(
            &state,
            by.clone(),
            DelegateRequest {
                goal: dispatch_goal.clone(),
                cwd: dispatch_cwd,
                agent_id: Some(effective_coder.agent.clone()),
                model: effective_coder.model.clone(),
                variant: effective_coder.variant.clone(),
                client_ref: Some(run.task_ref()),
                label: None,
                delivery: Some(Delivery::Session),
                computer_ids: request.computer_ids.clone(),
                mode: request.mode.clone(),
                machine: coder_target_machine,
                mentions: resolved_mentions.clone(),
                session_id: None,
                attachments: request.attachments.clone(),
            },
            effective_asid.as_deref(),
            Some(&request.goal),
            start_auto_approve,
            extra_pool_inst.as_deref(),
        )
        .await;
    if let Err(ref error) = delegated {
        let err_msg = error.to_string();
        if auto_failover
            && (run.state.failover_count as usize) < start_max_failovers
            && is_quota_or_capacity_error(&err_msg)
        {
            mark_candidate_exhausted(&mut run.state.exhausted_candidates, &effective_coder, true);
            if let Some(fallback) = select_fallback_candidate(
                &state,
                run.lead_failover_pool(),
                &run.state.exhausted_candidates,
                Some(&effective_coder.agent),
                requires_mcp,
            )
            .await
            {
                let prev_label = candidate_display(&effective_coder);
                let next_label = candidate_display(&fallback);
                run.state.failover_count = run.state.failover_count.saturating_add(1);
                let fo_num = run.state.failover_count;
                run.state.active_coder = Some(fallback.clone());
                run.state.coder_asid = None;
                run.state.steps.insert(
                    run.state.steps.len().saturating_sub(1),
                    PipelineStep {
                        kind: "failover".into(),
                        round: 1,
                        title: format!("Auto-switched Coder: {prev_label} → {next_label}"),
                        detail: concise_excerpt(&err_msg, 220),
                        status: "warning".into(),
                        asid: None,
                        task_id: None,
                        time_ms: now_ms(),
                    },
                );
                if let Some(last) = run.state.steps.last_mut() {
                    if last.kind == "coding" {
                        last.title = format!("Coding #1 · {}", fallback.agent);
                        last.asid = None;
                    }
                }
                effective_coder = fallback;
                let fo_machine = effective_coder
                    .machine
                    .clone()
                    .or_else(|| request.machine.clone());
                let fo_cwd = dispatch_cwd_for_machine(&state, &cwd, fo_machine.as_deref(), false);
                delegated = state
                    .tasks
                    .delegate_in_session(
                        &state,
                        by,
                        DelegateRequest {
                            goal: dispatch_goal,
                            cwd: fo_cwd,
                            agent_id: Some(effective_coder.agent.clone()),
                            model: effective_coder.model.clone(),
                            variant: effective_coder.variant.clone(),
                            client_ref: Some(format!("{}:failover:{fo_num}", run.task_ref())),
                            label: None,
                            delivery: Some(Delivery::Session),
                            computer_ids: request.computer_ids,
                            mode: request.mode,
                            machine: fo_machine,
                            mentions: resolved_mentions,
                            session_id: None,
                            attachments: request.attachments,
                        },
                        None,
                        Some(&request.goal),
                        start_auto_approve,
                        extra_pool_inst.as_deref(),
                    )
                    .await;
            }
        }
    }
    match &delegated {
        Ok(task) => {
            run.task_id = Some(task.task_id.clone());
            let _ = store::set_task_id(&state.db, run.id.clone(), task.task_id.clone()).await;
            if let Some((_, asid)) = agent_asid(&task.binding) {
                run.state.coder_asid = Some(asid.clone());
                if let Some(coding_step) = run
                    .state
                    .steps
                    .iter_mut()
                    .rev()
                    .find(|s| s.kind == "coding")
                {
                    coding_step.asid = Some(asid);
                }
            }
            if let Some(coding_step) = run
                .state
                .steps
                .iter_mut()
                .rev()
                .find(|s| s.kind == "coding")
            {
                coding_step.task_id = Some(task.task_id.clone());
            }
            let _ = store::save_state(&state.db, run.id.clone(), run.state.clone()).await;
        }
        Err(error) => {
            // Persisted reservation is deliberately not removed: a failed reply
            // cannot establish that no side effect happened in the agent runtime.
            tracing::warn!(run_id = %run.id, %error, "coordinator dispatch did not acknowledge success");
        }
    }
    view(&state, run).await
}

#[derive(Deserialize, Default)]
struct ReworkBody {
    #[serde(default)]
    feedback: Option<String>,
    #[serde(default)]
    selected_findings: Option<Vec<usize>>,
}

#[derive(Deserialize, Default)]
struct TriggerReviewBody {
    #[serde(default)]
    reviewer: Option<ReviewerSpec>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    focus: Option<String>,
}

#[derive(Deserialize)]
struct AuditStartBody {
    client_ref: String,
    cwd: String,
    coordinator: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    variant: Option<String>,
    #[serde(default)]
    asid: Option<String>,
    #[serde(default)]
    goal: Option<String>,
    #[serde(default)]
    reviewer: Option<ReviewerSpec>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    focus: Option<String>,
    #[serde(default)]
    max_review_rounds: Option<u8>,
    #[serde(default)]
    shepherd_pool: Vec<ReviewerSpec>,
    #[serde(default)]
    agent_pool: Vec<ReviewerSpec>,
    #[serde(default)]
    auto_failover: Option<bool>,
}

async fn collect_audit_deliverables(
    state: &AppState,
    run: &Run,
    coder_agent: &str,
    coder_summary: &str,
    scope: Option<&str>,
    tasks: &[TaskView],
) -> (Vec<ChangedFile>, String) {
    let dir = run.request.cwd.trim().to_string();
    let goal_owned = run.request.goal.clone();
    let branch_scope = scope.is_some_and(|s| s.trim().eq_ignore_ascii_case("branch"));
    let bases = if branch_scope {
        let dir_for_mb = dir.clone();
        let goal_for_mb = goal_owned.clone();
        tokio::task::spawn_blocking(move || {
            super::capture_branch_base_commits(&dir_for_mb, &goal_for_mb)
        })
        .await
        .unwrap_or_default()
    } else {
        run.state.base_commits.clone()
    };
    // Empty fingerprint map ensures ALL uncommitted working changes (or full branch changes)
    // are audited, including work done in earlier turns before Audit was clicked.
    let empty_fps = std::collections::BTreeMap::new();
    let root_ref = run.task_id.as_deref().unwrap_or("");
    let task_ref = run.task_ref();
    collect_deliverables(
        state,
        coder_agent,
        run.state.coder_asid.as_deref(),
        &run.request.cwd,
        &run.request.goal,
        coder_summary,
        if branch_scope {
            None
        } else {
            run.state.base_commit.as_deref()
        },
        &bases,
        &empty_fps,
        tasks,
        root_ref,
        &task_ref,
    )
    .await
}

async fn dispatch_on_demand_review(
    state: &AppState,
    run: &mut Run,
    owner: &str,
    requested_reviewer: Option<ReviewerSpec>,
    scope: Option<&str>,
    focus: Option<&str>,
) -> Result<(), (StatusCode, Json<Value>)> {
    let active_coder = run.effective_coder();
    let mut rev_spec = match requested_reviewer.or_else(|| run.effective_reviewer()) {
        Some(spec) => spec,
        None => select_fallback_candidate(
            state,
            run.lead_failover_pool(),
            &run.state.exhausted_candidates,
            Some(&active_coder.agent),
            false,
        )
        .await
        .ok_or_else(|| {
            api_error(
                StatusCode::CONFLICT,
                "reviewer_unavailable",
                "No healthy reviewer agent is currently available",
            )
        })?,
    };
    let auto_failover = run.auto_failover_enabled();
    let lead_pool_len = run.lead_failover_pool().len();
    let max_failovers = if lead_pool_len == 0 {
        4
    } else {
        lead_pool_len.min(6) as u8
    };
    let now = now_ms();
    let round = run.state.round.max(1);
    run.state.round = round;
    run.state.reviewed_round = round;
    run.state.accepted = false;

    if auto_failover && run.state.failover_count < max_failovers {
        if let Err((reason, agent_wide)) = check_candidate_quota(state, &rev_spec, false).await {
            mark_candidate_exhausted(&mut run.state.exhausted_candidates, &rev_spec, agent_wide);
            if let Some(next_rev) = select_fallback_candidate(
                state,
                run.lead_failover_pool(),
                &run.state.exhausted_candidates,
                Some(&active_coder.agent),
                false,
            )
            .await
            {
                let prev_label = candidate_display(&rev_spec);
                let next_label = candidate_display(&next_rev);
                run.state.failover_count = run.state.failover_count.saturating_add(1);
                run.state.steps.push(PipelineStep {
                    kind: "failover".into(),
                    round,
                    title: format!("Auto-switched Reviewer: {prev_label} → {next_label}"),
                    detail: concise_excerpt(&reason, 220),
                    status: "warning".into(),
                    asid: None,
                    task_id: None,
                    time_ms: now,
                });
                rev_spec = next_rev;
                run.state.reviewer_asid = None;
            }
        }
    }
    run.state.active_reviewer = Some(rev_spec.clone());

    let coder_summary = if let Some(ref asid) = run.state.coder_asid {
        latest_assistant_text(state, &active_coder.agent, asid)
            .await
            .or_else(|| run.state.coder_summary.clone())
            .unwrap_or_else(|| "(On-demand workspace audit requested by user.)".into())
    } else {
        run.state
            .coder_summary
            .clone()
            .unwrap_or_else(|| "(On-demand workspace audit requested by user.)".into())
    };
    run.state.coder_summary = Some(concise_excerpt(&coder_summary, 4000));

    let existing_tasks = if let Some(ref root) = run.task_id {
        load_orchestration_tasks(state, run, root)
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let (files, diff_summary) = collect_audit_deliverables(
        state,
        run,
        &active_coder.agent,
        &coder_summary,
        scope,
        &existing_tasks,
    )
    .await;
    if !files.is_empty() {
        run.state.files = files;
    }

    let session_goals = collect_session_user_goals(
        state,
        &active_coder.agent,
        run.state.coder_asid.as_deref(),
        &run.request.goal,
    )
    .await;
    let prompt = run.build_review_prompt(
        round,
        run.state.max_rounds,
        &coder_summary,
        &diff_summary,
        focus,
        true,
        Some(&session_goals),
    );
    let by = Requested {
        forwarding: ForwardingContext::Unknown,
        by: TaskPrincipal {
            kind: PrincipalKind::Device,
            id: owner.to_string(),
        },
        origin: TaskOrigin::Device,
        parent: run.task_id.clone().map(TaskId),
        name: None,
        server_id: None,
    };
    let rev_machine = rev_spec
        .machine
        .clone()
        .or_else(|| run.request.machine.clone());
    let rev_cwd = dispatch_cwd_for_machine(state, &run.request.cwd, rev_machine.as_deref(), true);
    let client_ref = format!("{}:review:{round}:audit:{now}", run.task_ref());
    let mut delegated = state
        .tasks
        .delegate_in_session(
            state,
            by.clone(),
            DelegateRequest {
                goal: prompt.clone(),
                cwd: rev_cwd.clone(),
                agent_id: Some(rev_spec.agent.clone()),
                model: rev_spec.model.clone(),
                variant: rev_spec.variant.clone(),
                client_ref: Some(client_ref.clone()),
                label: Some(format!("Audit #{round}")),
                delivery: Some(Delivery::Session),
                computer_ids: run.request.computer_ids.clone(),
                mode: None,
                machine: rev_machine.clone(),
                mentions: run.request.mentions.clone(),
                session_id: None,
                attachments: vec![],
            },
            run.state.reviewer_asid.as_deref(),
            Some(&format!("Shepherd Code Audit #{round}")),
            true,
            None,
        )
        .await;
    if delegated.is_err() && run.state.reviewer_asid.is_some() {
        run.state.reviewer_asid = None;
        delegated = state
            .tasks
            .delegate_in_session(
                state,
                by,
                DelegateRequest {
                    goal: prompt,
                    cwd: rev_cwd,
                    agent_id: Some(rev_spec.agent.clone()),
                    model: rev_spec.model.clone(),
                    variant: rev_spec.variant.clone(),
                    client_ref: Some(format!("{client_ref}:fresh")),
                    label: Some(format!("Audit #{round}")),
                    delivery: Some(Delivery::Session),
                    computer_ids: run.request.computer_ids.clone(),
                    mode: None,
                    machine: rev_machine,
                    mentions: run.request.mentions.clone(),
                    session_id: None,
                    attachments: vec![],
                },
                None,
                Some(&format!("Shepherd Code Audit #{round}")),
                true,
                None,
            )
            .await;
    }
    let task = delegated.map_err(|err| {
        api_error(
            StatusCode::CONFLICT,
            "reviewer_dispatch_failed",
            &format!("Could not dispatch code audit: {err}"),
        )
    })?;
    if run.task_id.is_none() {
        run.task_id = Some(task.task_id.clone());
        let _ = store::set_task_id(&state.db, run.id.clone(), task.task_id.clone()).await;
    }
    if let Some((_, asid)) = agent_asid(&task.binding) {
        run.state.reviewer_asid = Some(asid);
    }
    link_child_session(
        state,
        run.state.coder_asid.as_deref(),
        &rev_spec.agent,
        run.state.reviewer_asid.as_deref(),
        Some(&task.task_id),
    )
    .await;
    run.state.reviewer_task_id = Some(task.task_id.clone());
    run.state.mao_phase = "reviewing".into();
    run.state.steps.push(PipelineStep {
        kind: "review".into(),
        round,
        title: format!("Code audit #{round} · {}", candidate_display(&rev_spec)),
        detail: if diff_summary.trim().is_empty() {
            "Auditing workspace implementation…".into()
        } else {
            concise_excerpt(&diff_summary, 220)
        },
        status: "running".into(),
        asid: run.state.reviewer_asid.clone(),
        task_id: Some(task.task_id),
        time_ms: now,
    });
    store::save_state(&state.db, run.id.clone(), run.state.clone())
        .await
        .map_err(internal)?;
    Ok(())
}

/// Start an immediate Read-Only Strong-Model Audit (`POST /api/orchestrations/audit`)
/// on an existing coding session or workspace without sending a new coding turn first.
async fn start_audit(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<AuditStartBody>, axum::extract::rejection::JsonRejection>,
) -> ApiResult<Json<Value>> {
    let owner = require_device(&state, &headers)?;
    let Json(req) = body.map_err(|_| {
        api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Invalid audit request",
        )
    })?;
    use crate::tasks::service::{task_directory, valid_name};
    let reviewer_valid = req.reviewer.as_ref().is_none_or(|rev| {
        valid_name(&rev.agent)
            && rev.model.as_deref().is_none_or(valid_name)
            && rev.variant.as_deref().is_none_or(valid_name)
            && rev.machine.as_deref().is_none_or(valid_name)
    });
    let valid_pool_slice = |slice: &[ReviewerSpec]| {
        slice.len() <= 12
            && slice.iter().all(|item| {
                valid_name(&item.agent)
                    && item.model.as_deref().is_none_or(valid_name)
                    && item.variant.as_deref().is_none_or(valid_name)
                    && item.machine.as_deref().is_none_or(valid_name)
            })
    };
    let pool_valid = valid_pool_slice(&req.shepherd_pool) && valid_pool_slice(&req.agent_pool);
    if !valid_name(&req.client_ref)
        || !valid_name(&req.coordinator)
        || req.model.as_deref().is_some_and(|v| !valid_name(v))
        || req.variant.as_deref().is_some_and(|v| !valid_name(v))
        || req.asid.as_deref().is_some_and(|v| !valid_name(v))
        || !reviewer_valid
        || !pool_valid
    {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Invalid audit parameters",
        ));
    }
    if let Some(existing) = store::by_ref(&state.db, owner.clone(), req.client_ref.clone())
        .await
        .map_err(internal)?
    {
        return view(&state, existing).await;
    }
    let expanded =
        crate::agents::directories::expand_directory_param(Some(&req.cwd)).unwrap_or_default();
    let cwd = task_directory(&expanded)
        .map_err(|_| {
            api_error(
                StatusCode::BAD_REQUEST,
                "invalid_directory",
                "An existing absolute working directory is required",
            )
        })?
        .to_string_lossy()
        .into_owned();

    let mut inferred_title: Option<String> = None;
    if let Some(asid) = req.asid.as_deref() {
        if let Some(manager) = state
            .agent_runtime
            .manager_for_agent(&req.coordinator)
            .await
        {
            if let Ok(info) = manager.sessions().get_session(asid).await {
                let t = info.title.trim();
                if !t.is_empty()
                    && t != asid
                    && !t.starts_with("[Shepherd ")
                    && !t.starts_with("[MAO ")
                {
                    inferred_title = Some(t.to_string());
                }
            }
        }
    }
    let goal = req
        .goal
        .as_deref()
        .map(str::trim)
        .filter(|g| !g.is_empty())
        .map(str::to_string)
        .or_else(|| inferred_title.clone())
        .unwrap_or_else(|| {
            "Audit current workspace changes for correctness, edge cases, regressions, and security."
                .to_string()
        });

    let start_req = Start {
        client_ref: req.client_ref,
        goal,
        cwd,
        coordinator: req.coordinator,
        model: req.model,
        variant: req.variant,
        asid: req.asid.clone(),
        attachments: Vec::new(),
        mode: None,
        reviewer: req.reviewer.clone(),
        max_review_rounds: Some(req.max_review_rounds.unwrap_or(2).clamp(1, 5)),
        computer_ids: Vec::new(),
        mentions: Vec::new(),
        machine: None,
        auto_approve: Some(true),
        shepherd_pool: req.shepherd_pool,
        agent_pool: req.agent_pool,
        auto_failover: Some(req.auto_failover.unwrap_or(true)),
        auto_review: Some(false),
    };
    let (mut run, fresh) = store::reserve(&state.db, owner.clone(), start_req)
        .await
        .map_err(internal)?;
    if !fresh {
        return view(&state, run).await;
    }
    run.state.coder_asid = req.asid;
    run.state.original_coder_title = inferred_title;
    if let Some(first) = run.state.steps.first_mut() {
        first.status = "completed".into();
        first.title = format!("Workspace ready · {}", run.request.coordinator);
        first.detail = "Auditing session changes with configured Reviewer…".into();
    }
    dispatch_on_demand_review(
        &state,
        &mut run,
        &owner,
        req.reviewer,
        req.scope.as_deref(),
        req.focus.as_deref(),
    )
    .await?;
    view(&state, run).await
}

/// Trigger an on-demand Strong-Model Review & Audit (`POST /api/orchestrations/{id}/review`)
/// on an existing orchestration run (e.g., after coding in model-led / manual-review mode).
async fn trigger_review(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Option<Json<Option<TriggerReviewBody>>>,
) -> ApiResult<Json<Value>> {
    let owner = require_device(&state, &headers)?;
    let lock = reconcile_lock(&id);
    let guard = lock.lock().await;
    let mut run = load_run_for_action(&state, id, &owner).await?;
    if run.state.mao_phase == "reviewing" {
        return Err(api_error(
            StatusCode::CONFLICT,
            "review_busy",
            "A code review is already running for this orchestration",
        ));
    }
    let req_body = body.and_then(|Json(b)| b).unwrap_or_default();
    if let Some(ref rev) = req_body.reviewer {
        use crate::tasks::service::valid_name;
        if !valid_name(&rev.agent)
            || rev.model.as_deref().is_some_and(|v| !valid_name(v))
            || rev.variant.as_deref().is_some_and(|v| !valid_name(v))
            || rev.machine.as_deref().is_some_and(|v| !valid_name(v))
        {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "Invalid reviewer specification",
            ));
        }
    }
    dispatch_on_demand_review(
        &state,
        &mut run,
        &owner,
        req_body.reviewer,
        req_body.scope.as_deref(),
        req_body.focus.as_deref(),
    )
    .await?;
    drop(guard);
    view(&state, run).await
}

#[derive(Deserialize, Default)]
struct AdvisorBody {
    #[serde(default)]
    question: Option<String>,
    #[serde(default)]
    agent: Option<String>,
}

/// On-demand Advisor consultation (`POST /api/orchestrations/{id}/advisor`):
/// asks a different strong healthy agent for concise read-only advice without
/// breaking the Sticky Parent's warm prompt cache.
async fn ask_advisor(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Option<Json<Option<AdvisorBody>>>,
) -> ApiResult<Json<Value>> {
    let owner = require_device(&state, &headers)?;
    let lock = reconcile_lock(&id);
    let guard = lock.lock().await;
    let mut run = load_run_for_action(&state, id, &owner).await?;
    if run.state.advisor_task_id.is_some() {
        return Err(api_error(
            StatusCode::CONFLICT,
            "advisor_busy",
            "An advisor consultation is already running for this orchestration",
        ));
    }
    let req_body = body.and_then(|Json(b)| b).unwrap_or_default();
    let active_coder = run.effective_coder();
    let candidates = super::router::probe_pool(&state, &run.request, false).await;
    let healthy: Vec<&super::router::CandidateStatus> = candidates
        .iter()
        .filter(|c| c.health == "healthy")
        .collect();

    let advisor_spec = if let Some(ref requested_agent) = req_body.agent {
        healthy
            .iter()
            .find(|c| c.spec.agent.eq_ignore_ascii_case(requested_agent))
            .map(|c| c.spec.clone())
    } else {
        // Prefer a healthy reviewer or a different healthy agent from the pool so we get
        // a genuine second opinion without duplicating the active coder model.
        run.effective_reviewer()
            .filter(|r| {
                !r.agent.eq_ignore_ascii_case(&active_coder.agent)
                    && healthy
                        .iter()
                        .any(|c| c.spec.agent.eq_ignore_ascii_case(&r.agent))
            })
            .or_else(|| {
                healthy
                    .iter()
                    .find(|c| !c.spec.agent.eq_ignore_ascii_case(&active_coder.agent))
                    .map(|c| c.spec.clone())
            })
            .or_else(|| healthy.first().map(|c| c.spec.clone()))
    }
    .ok_or_else(|| {
        api_error(
            StatusCode::CONFLICT,
            "advisor_unavailable",
            "No healthy advisor agent is currently available",
        )
    })?;

    let (_, diff_summary) = if !run.state.base_commits.is_empty() {
        let dir = run.request.cwd.clone();
        let goal = run.request.goal.clone();
        let bases = run.state.base_commits.clone();
        let fps = run.state.base_worktree_fingerprints.clone();
        let legacy = run.state.base_commit.clone();
        tokio::task::spawn_blocking(move || {
            super::collect_local_repos_diff_since(&dir, &goal, &bases, &fps, legacy.as_deref())
        })
        .await
        .unwrap_or_default()
    } else {
        (Vec::new(), String::new())
    };

    let prompt = super::router::build_advisor_prompt(
        &run.request.goal,
        req_body.question.as_deref(),
        run.state.coder_summary.as_deref(),
        &diff_summary,
    );
    let now = now_ms();
    let by = Requested {
        forwarding: ForwardingContext::Unknown,
        by: TaskPrincipal {
            kind: PrincipalKind::Device,
            id: owner,
        },
        origin: TaskOrigin::Device,
        parent: run.task_id.clone().map(TaskId),
        name: None,
        server_id: None,
    };
    let delegated = state
        .tasks
        .delegate_in_session(
            &state,
            by,
            DelegateRequest {
                goal: prompt,
                cwd: Some(run.request.cwd.clone()),
                agent_id: Some(advisor_spec.agent.clone()),
                model: advisor_spec.model.clone(),
                variant: advisor_spec.variant.clone(),
                client_ref: Some(format!("{}:advisor:{now}", run.task_ref())),
                label: Some("Advisor".into()),
                delivery: Some(Delivery::Session),
                computer_ids: run.request.computer_ids.clone(),
                mode: None,
                machine: advisor_spec
                    .machine
                    .clone()
                    .or_else(|| run.request.machine.clone()),
                mentions: run.request.mentions.clone(),
                session_id: None,
                attachments: vec![],
            },
            run.state.advisor_asid.as_deref(),
            Some("Shepherd Advisor"),
            true,
            None,
        )
        .await
        .map_err(|err| {
            api_error(
                StatusCode::CONFLICT,
                "advisor_dispatch_failed",
                &format!("Could not dispatch advisor: {err}"),
            )
        })?;

    if let Some((_, asid)) = agent_asid(&delegated.binding) {
        run.state.advisor_asid = Some(asid);
    }
    link_child_session(
        &state,
        run.state.coder_asid.as_deref(),
        &advisor_spec.agent,
        run.state.advisor_asid.as_deref(),
        Some(&delegated.task_id),
    )
    .await;
    run.state.advisor_agent = Some(advisor_spec.agent.clone());
    run.state.advisor_task_id = Some(delegated.task_id.clone());
    run.state.steps.push(PipelineStep {
        kind: "advisor".into(),
        round: run.state.round,
        title: format!("Advisor · {}", candidate_display(&advisor_spec)),
        detail: req_body
            .question
            .as_deref()
            .map(|q| concise_excerpt(q, 200))
            .unwrap_or_else(|| "Consulting read-only advisor for second opinion…".into()),
        status: "running".into(),
        asid: run.state.advisor_asid.clone(),
        task_id: Some(delegated.task_id.clone()),
        time_ms: now,
    });
    store::save_state(&state.db, run.id.clone(), run.state.clone())
        .await
        .map_err(internal)?;
    drop(guard);
    view(&state, run).await
}

fn format_findings_for_rework(findings: &[super::ReviewFinding]) -> String {
    if findings.is_empty() {
        return String::new();
    }
    let items = findings
        .iter()
        .take(16)
        .map(|f| {
            format!(
                "- [{}] {} | {}",
                f.severity.to_ascii_uppercase(),
                f.location,
                f.message
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!("\n\nStructured findings to fix:\n{items}")
}

async fn load_run_for_action(
    state: &AppState,
    id: String,
    caller: &str,
) -> Result<Run, (StatusCode, Json<Value>)> {
    let run = store::read(&state.db, id)
        .await
        .map_err(internal)?
        .ok_or_else(|| {
            api_error(
                StatusCode::NOT_FOUND,
                "orchestration_not_found",
                "Orchestration not found",
            )
        })?;
    if run.owner != caller && caller != crate::platform::local_client::DEVICE_ID {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "orchestration_forbidden",
            "Only the device that created this orchestration can modify it",
        ));
    }
    Ok(run)
}

async fn approve(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let owner = require_device(&state, &headers)?;
    let mut run = load_run_for_action(&state, id, &owner).await?;
    run.state.accepted = true;
    run.state.mao_phase = "approved".into();
    run.state.verdict = Some("approved".into());
    run.state.steps.push(PipelineStep {
        kind: "verdict".into(),
        round: run.state.round,
        title: "Accepted manually".into(),
        detail: "Approved via control API".into(),
        status: "completed".into(),
        asid: None,
        task_id: None,
        time_ms: now_ms(),
    });
    store::save_state(&state.db, run.id.clone(), run.state.clone())
        .await
        .map_err(internal)?;
    view(&state, run).await
}

async fn rework(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Option<Json<Option<ReworkBody>>>,
) -> ApiResult<Json<Value>> {
    let owner = require_device(&state, &headers)?;
    let mut run = load_run_for_action(&state, id, &owner).await?;
    let next_round = run.state.round.saturating_add(1);
    if next_round > run.state.max_rounds {
        run.state.max_rounds = next_round;
    }
    run.state.round = next_round;
    run.state.mao_phase = "coding".into();
    run.state.accepted = false;

    let rework_body = body.and_then(|Json(b)| b).unwrap_or_default();
    let feedback = rework_body
        .feedback
        .or_else(|| run.state.review_summary.clone())
        .unwrap_or_else(|| "Continue improving based on review findings.".into());
    let chosen_findings: Vec<super::ReviewFinding> = match rework_body.selected_findings {
        Some(indices) => indices
            .into_iter()
            .filter_map(|i| run.state.findings.get(i).cloned())
            .collect(),
        None => run.state.findings.clone(),
    };
    let issues_block = format_findings_for_rework(&chosen_findings);
    let rework_goal = format!(
        "[Shepherd Manual Rework · Round {next_round}/{}]\n\nGoal:\n{}\n\nFeedback:\n{feedback}{issues_block}",
        run.state.max_rounds, run.request.goal
    );
    let by = Requested {
        forwarding: ForwardingContext::Unknown,
        by: TaskPrincipal {
            kind: PrincipalKind::Device,
            id: owner,
        },
        origin: TaskOrigin::Device,
        parent: run.task_id.clone().map(TaskId),
        name: None,
        server_id: None,
    };
    let active_coder = run.effective_coder();
    let make_rework_req = |suffix: &str| DelegateRequest {
        goal: rework_goal.clone(),
        cwd: Some(run.request.cwd.clone()),
        agent_id: Some(active_coder.agent.clone()),
        model: active_coder.model.clone(),
        variant: active_coder.variant.clone(),
        client_ref: Some(format!("{}:rework:{next_round}{suffix}", run.task_ref())),
        label: Some(format!("Rework #{next_round}")),
        delivery: Some(Delivery::Session),
        computer_ids: run.request.computer_ids.clone(),
        mode: run.request.mode.clone(),
        machine: active_coder
            .machine
            .clone()
            .or_else(|| run.request.machine.clone()),
        mentions: run.request.mentions.clone(),
        session_id: None,
        attachments: vec![],
    };
    let mut delegated = state
        .tasks
        .delegate_in_session(
            &state,
            by.clone(),
            make_rework_req(""),
            run.state.coder_asid.as_deref(),
            Some(&format!("Shepherd Rework #{next_round}")),
            run.request.auto_approve.unwrap_or(true),
            None,
        )
        .await;
    if delegated.is_err() && run.state.coder_asid.is_some() {
        // Previous lead session may have disappeared across a restart; retry cleanly in a fresh session.
        delegated = state
            .tasks
            .delegate_in_session(
                &state,
                by,
                make_rework_req(":fresh"),
                None,
                Some(&format!("Shepherd Rework #{next_round}")),
                run.request.auto_approve.unwrap_or(true),
                None,
            )
            .await;
    }
    let rework_tid = match &delegated {
        Ok(task) => {
            if let Some((_, asid)) = agent_asid(&task.binding) {
                run.state.coder_asid = Some(asid);
            }
            Some(task.task_id.clone())
        }
        Err(error) => {
            run.state.mao_phase = "failed".into();
            run.state.review_summary = Some(format!("Rework dispatch failed: {error}"));
            None
        }
    };
    run.state.steps.push(PipelineStep {
        kind: "rework".into(),
        round: next_round,
        title: format!("Rework #{next_round} · {}", active_coder.agent),
        detail: match &delegated {
            Ok(_) => concise_excerpt(&feedback, 220),
            Err(error) => error.to_string(),
        },
        status: if delegated.is_ok() {
            "running".into()
        } else {
            "failed".into()
        },
        asid: run.state.coder_asid.clone(),
        task_id: rework_tid,
        time_ms: now_ms(),
    });
    store::save_state(&state.db, run.id.clone(), run.state.clone())
        .await
        .map_err(internal)?;
    view(&state, run).await
}

async fn cancel(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let owner = require_device(&state, &headers)?;
    let mut run = load_run_for_action(&state, id, &owner).await?;
    run.state.mao_phase = "cancelled".into();
    run.state.accepted = false;
    for step in &mut run.state.steps {
        if step.status == "running" {
            step.status = "cancelled".into();
        }
    }
    run.state.steps.push(PipelineStep {
        kind: "system".into(),
        round: run.state.round,
        title: "Stopped".into(),
        detail: "Cancelled via control API".into(),
        status: "cancelled".into(),
        asid: None,
        task_id: None,
        time_ms: now_ms(),
    });
    let principal = TaskPrincipal {
        kind: PrincipalKind::Device,
        id: owner,
    };
    if let Some(ref tid) = run.task_id {
        let _ = state
            .tasks
            .cancel(&state, &principal, &TaskId(tid.clone()))
            .await;
    }
    if let Some(ref rtid) = run.state.reviewer_task_id {
        let _ = state
            .tasks
            .cancel(&state, &principal, &TaskId(rtid.clone()))
            .await;
    }
    if let Some(ref atid) = run.state.advisor_task_id.take() {
        let _ = state
            .tasks
            .cancel(&state, &principal, &TaskId(atid.clone()))
            .await;
    }
    store::save_state(&state.db, run.id.clone(), run.state.clone())
        .await
        .map_err(internal)?;
    view(&state, run).await
}

async fn repeated(state: &AppState, run: Run, request: Start) -> ApiResult<Json<Value>> {
    if run.request != request {
        return Err(api_error(
            StatusCode::CONFLICT,
            "client_ref_conflict",
            "client_ref already belongs to a different request",
        ));
    }
    view(state, run).await
}
