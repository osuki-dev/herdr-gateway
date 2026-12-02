//! Telling a parent how its delegation ended, so it need not poll.
//!
//! `tasks.delegate` records where it was asked from ([`NoticeTarget`]): the
//! agent service's session. (A pane target, recorded for a terminal agent
//! by gateways that drove them, is given up: nothing is typed into panes.)
//! When the
//! child reaches a reported state ([`REPORTED_STATES`]) and that session is
//! idle -- its turn over -- one plain line goes into it, as a user message
//! would: `mini finished: <summary>`. A parent still in its turn (inside a
//! `tasks.wait`, say) is sent nothing; the wait answers it, and a state a
//! wait returned is not sent again. Each state is told once, recorded on
//! the child in the store, so a restart does not tell it twice.

use std::time::Duration;

use super::domain::{now_ms, NoticeTarget, Task, TaskBinding, TaskState, REPORTED_STATES};
use super::events::TaskDomainEvent;
use crate::agents::domain::{AgentDomainEvent, AgentSessionStatus};
use crate::AppState;

/// How far back an untold state is still worth telling.
const LOOKBACK: Duration = Duration::from_secs(24 * 60 * 60);
/// Untold states looked at per pass, newest first: one a parent cannot take
/// yet never keeps a newer one waiting, and one it never will is resolved
/// at once.
const BATCH: usize = 50;
/// A pass also runs this often, so a waiting parent's line stays current.
const SWEEP: Duration = Duration::from_secs(30);
/// How long a failed send is tried again before its result is given up.
const RETRY_WITHIN: Duration = Duration::from_secs(60 * 60);

/// The longest result a line carries.
const MAX_RESULT_CHARS: usize = 4000;

/// Tell parents for the life of the gateway: on every child update to a
/// reported state, every session going idle, and every [`SWEEP`].
pub(crate) fn spawn(state: AppState) {
    let mut tasks = state.task_events.subscribe();
    let mut agents = state.agent_runtime.subscribe_events();
    tokio::spawn(async move {
        use tokio::sync::broadcast::error::RecvError;
        let mut sweep = tokio::time::interval(SWEEP);
        sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = sweep.tick() => {
                    state.tasks.republish_waiting_parents().await;
                }
                event = tasks.recv() => match event {
                    Ok(TaskDomainEvent::Updated { task, .. }) if REPORTED_STATES.contains(&task.state) => {}
                    Ok(_) => continue,
                    Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => return,
                },
                event = agents.recv() => match event {
                    Ok(AgentDomainEvent::StatusChanged { status: AgentSessionStatus::Idle, .. }) => {}
                    Ok(_) => continue,
                    Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => return,
                },
            }
            deliver(&state).await;
        }
    });
}

/// One pass: tell every idle parent its child's untold state. How many were told.
pub(crate) async fn deliver(state: &AppState) -> usize {
    let since = now_ms().saturating_sub(LOOKBACK.as_millis() as u64);
    let pending = match state.tasks.pending_notices_with_barrier(since, BATCH).await {
        Ok(pending) => pending,
        Err(error) => {
            tracing::debug!(%error, "notices: pending lookup failed");
            return 0;
        }
    };
    let mut immediate = Vec::new();
    let mut group_index: std::collections::HashMap<(NoticeTarget, String), usize> =
        std::collections::HashMap::new();
    let mut barrier_groups: Vec<(NoticeTarget, String, Vec<Task>)> = Vec::new();
    for item in pending {
        // A child waiting for input surfaces right away so it never deadlocks a batch.
        if item.task.state != TaskState::Waiting {
            if let Some(group) = item.barrier_group {
                let key = (item.target.clone(), group.clone());
                if let Some(&idx) = group_index.get(&key) {
                    barrier_groups[idx].2.push(item.task);
                } else {
                    group_index.insert(key, barrier_groups.len());
                    barrier_groups.push((item.target, group, vec![item.task]));
                }
                continue;
            }
        }
        immediate.push((item.task, item.target));
    }

    let mut told = 0;
    for (child, target) in immediate {
        told += deliver_one(state, child, &target).await;
    }
    for (target, group, mut children) in barrier_groups {
        children.sort_by_key(|t| (t.created_ms, t.seq));
        let all_members = match state
            .tasks
            .barrier_group_tasks(&target, &group, since)
            .await
        {
            Ok(members) => members,
            Err(error) => {
                tracing::debug!(%error, barrier_group = %group, "notices: barrier lookup failed");
                continue;
            }
        };
        if all_members
            .iter()
            .any(|member| !REPORTED_STATES.contains(&member.state))
        {
            // At least one sibling in this barrier group is still running; hold
            // until the whole batch settles so the parent wakes only once.
            continue;
        }
        told += deliver_barrier_group(state, &target, &group, all_members.len(), children).await;
    }
    told
}

async fn deliver_one(state: &AppState, child: Task, target: &NoticeTarget) -> usize {
    let readiness = match parent_ended(state, &child).await {
        Some(why) => Ready::Never(why),
        None => ready(state, target).await,
    };
    match readiness {
        Ready::NotYet => return 0,
        // The record is the Home row and the parent's own summary.
        Ready::Never(why) => {
            tracing::info!(task = %child.id.0, why, "notices: the parent is not told");
            state.tasks.told_task(&child).await;
            return 0;
        }
        Ready::Now => {}
    }
    let line = message(state, &child).await;
    match send(state, target, &line).await {
        Ok(()) => {
            state.tasks.told_task(&child).await;
            1
        }
        // A send that failed is tried again within the same hour, no longer.
        Err(error) if recent(&child) => {
            tracing::debug!(task = %child.id.0, %error, "notices: not told yet");
            0
        }
        Err(error) => {
            tracing::info!(task = %child.id.0, %error, "notices: the parent is not told");
            state.tasks.told_task(&child).await;
            0
        }
    }
}

async fn deliver_barrier_group(
    state: &AppState,
    target: &NoticeTarget,
    group: &str,
    total_members: usize,
    children: Vec<Task>,
) -> usize {
    if children.is_empty() {
        return 0;
    }
    let mut active_children = Vec::with_capacity(children.len());
    for child in children {
        if let Some(why) = parent_ended(state, &child).await {
            tracing::info!(task = %child.id.0, barrier_group = %group, why, "notices: the parent is not told");
            state.tasks.told_task(&child).await;
        } else {
            active_children.push(child);
        }
    }
    if active_children.is_empty() {
        return 0;
    }
    match ready(state, target).await {
        Ready::NotYet => return 0,
        Ready::Never(why) => {
            for child in &active_children {
                tracing::info!(task = %child.id.0, barrier_group = %group, why, "notices: the parent is not told");
                state.tasks.told_task(child).await;
            }
            return 0;
        }
        Ready::Now => {}
    }
    let line = if active_children.len() == 1 {
        message(state, &active_children[0]).await
    } else {
        batch_message(
            state,
            group,
            total_members.max(active_children.len()),
            &active_children,
        )
        .await
    };
    let any_recent = active_children.iter().any(recent);
    match send(state, target, &line).await {
        Ok(()) => {
            let count = active_children.len();
            for child in &active_children {
                state.tasks.told_task(child).await;
            }
            count
        }
        Err(error) if any_recent => {
            tracing::debug!(barrier_group = %group, %error, "notices: batch not told yet");
            0
        }
        Err(error) => {
            for child in &active_children {
                tracing::info!(task = %child.id.0, barrier_group = %group, %error, "notices: the parent is not told");
                state.tasks.told_task(child).await;
            }
            0
        }
    }
}

/// Consolidated single-line parent wakeup for a settled parallel `barrier_group`.
pub(crate) async fn batch_message(
    state: &AppState,
    group: &str,
    total_members: usize,
    children: &[Task],
) -> String {
    let label = one_plain_line(group, 80);
    let label = label.trim_start_matches(['/', '!', ':', ' ']);
    let header = format!(
        "Parallel batch \"{label}\" settled ({}/{}): ",
        children.len(),
        total_members
    );
    let per_item_budget =
        (MAX_RESULT_CHARS.saturating_sub(header.len()) / children.len().max(1)).clamp(120, 1200);
    let mut parts = Vec::with_capacity(children.len());
    for (idx, child) in children.iter().enumerate() {
        let entry = one_plain_line(&message(state, child).await, per_item_budget);
        parts.push(format!("[{}] {}", idx + 1, entry));
    }
    one_plain_line(&format!("{header}{}", parts.join(" | ")), MAX_RESULT_CHARS)
}

/// Why a child's parent task will never take its result: it ended (the
/// owner cancelled it, say) -- telling it would start a turn nobody wants.
async fn parent_ended(state: &AppState, child: &Task) -> Option<&'static str> {
    let parent = child.parent.as_ref()?;
    let parent = state.tasks.task(parent).await.ok()??;
    parent
        .state
        .is_terminal()
        .then_some("the parent task has ended")
}

/// Whether a target can be told now.
enum Ready {
    Now,
    /// Its turn is not over yet.
    NotYet,
    /// It never will be: the session is gone, or the target is a pane.
    Never(&'static str),
}

/// Whether `child`'s untold move is recent enough to try a failed send again.
fn recent(child: &Task) -> bool {
    now_ms().saturating_sub(child.updated_ms) < RETRY_WITHIN.as_millis() as u64
}

async fn ready(state: &AppState, target: &NoticeTarget) -> Ready {
    match target {
        NoticeTarget::Session { agent_id, asid } => {
            if state.tasks.is_busy(asid) {
                return Ready::NotYet;
            }
            let Some(manager) = state.agent_runtime.manager_for_agent(agent_id).await else {
                return Ready::NotYet;
            };
            match manager.sessions().get_session(asid).await {
                Ok(session)
                    if !matches!(
                        session.status,
                        AgentSessionStatus::Busy | AgentSessionStatus::Retry
                    ) =>
                {
                    Ready::Now
                }
                Err(error) if super::driver::session_gone(&error) => {
                    Ready::Never("the parent session is gone")
                }
                _ => Ready::NotYet,
            }
        }
        // Recorded for a terminal agent by an older gateway: nothing is
        // typed into a pane any more.
        NoticeTarget::Pane { .. } => Ready::Never("pane agents are no longer supported"),
    }
}

async fn send(state: &AppState, target: &NoticeTarget, line: &str) -> anyhow::Result<()> {
    let NoticeTarget::Session { agent_id, asid } = target else {
        anyhow::bail!("pane agents are no longer supported");
    };
    let manager = state
        .agent_runtime
        .manager_for_agent(agent_id)
        .await
        .ok_or_else(|| anyhow::anyhow!("{agent_id} is not attached"))?;
    manager
        .prompts()
        .send_prompt(
            &crate::agents::domain::AgentSessionId(asid.clone()),
            line,
            &[],
            None,
        )
        .await?;
    Ok(())
}

/// `text` as one line of plain prose: escape sequences (CSI, OSC and other
/// `ESC` forms) and control characters gone, line breaks and tabs turned
/// into single spaces, at most `max` characters.
pub(crate) fn one_plain_line(text: &str, max: usize) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                // CSI: parameters, then one final byte.
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('\u{40}'..='\u{7e}').contains(&c) {
                            break;
                        }
                    }
                }
                // OSC, DCS, SOS, PM, APC: up to BEL or ST.
                Some(']' | 'P' | 'X' | '^' | '_') => {
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' || (c == '\u{1b}' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\r' | '\n' | '\t' => plain.push(' '),
            c if c.is_control() => {}
            c => plain.push(c),
        }
    }
    plain
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max)
        .collect()
}

/// The line a parent is told: who, how it ended, and what it said.
pub(crate) async fn message(state: &AppState, child: &Task) -> String {
    let who = match &child.binding {
        TaskBinding::Peer { peer_name, .. } => one_plain_line(peer_name, 80),
        _ => format!(
            "The task \"{}\"",
            one_plain_line(
                &super::marker::title(
                    child.label.as_deref(),
                    child.session_title.as_deref(),
                    &child.goal
                ),
                120
            )
        ),
    };
    // The line starts with `who`: never a slash command, a shell escape or
    // a vim-style command.
    let who = who.trim_start_matches(['/', '!', ':', ' ']);
    let who = if who.is_empty() { "A sub-task" } else { who };
    // A session delegation's last message in full; else the summary line.
    let answer = match &child.binding {
        TaskBinding::AgentSession { asid, .. }
            if matches!(child.state, TaskState::Done | TaskState::IdleUnconfirmed) =>
        {
            super::service::full_answer(state, asid, child.created_ms).await
        }
        _ => None,
    };
    let (redacted_raw, _) = crate::mcp::reducer::redact_secrets(
        &answer.or_else(|| child.summary.clone()).unwrap_or_default(),
    );
    let result = one_plain_line(&redacted_raw, MAX_RESULT_CHARS);
    let (how, fallback) = match child.state {
        TaskState::Done => ("finished", "it is done."),
        TaskState::Waiting => ("needs an answer", "it is waiting for you."),
        TaskState::IdleUnconfirmed => (
            "stopped without saying it is finished",
            "it left no message.",
        ),
        TaskState::Cancelled => ("could not finish", "it was cancelled."),
        _ => ("could not finish", "it failed."),
    };
    let result = if result.is_empty() { fallback } else { &result };
    format!("{who} {how}: {result}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::domain::AgentSessionId;
    use crate::tasks::domain::{PrincipalKind, TaskId, TaskKind, TaskOrigin, TaskPrincipal};
    use crate::test_support::{test_device, test_state, FakeAgent};

    fn child(state: TaskState, summary: Option<&str>) -> Task {
        let now = now_ms();
        Task {
            id: TaskId::new(),
            kind: TaskKind::Delegation,
            goal: "build it".into(),
            cwd: None,
            binding: TaskBinding::Peer {
                peer_id: "peer-mini".into(),
                peer_server_id: "srv-mini".into(),
                remote_task_id: "t_r".into(),
                peer_name: "mini".into(),
            },
            state,
            summary: summary.map(Into::into),
            exit_code: None,
            created_by: TaskPrincipal {
                kind: PrincipalKind::Assistant,
                id: "a".into(),
            },
            created_ms: now,
            updated_ms: now,
            seq: 0,
            parent: None,
            origin: TaskOrigin::Agent,
            label: None,
            requester_name: None,
            session_title: None,
            mentions: Vec::new(),
            client_ref: None,
            requester_server_id: None,
            reopened_ms: None,
            reopen_count: 0,
        }
    }

    /// The line typed into a parent stays plain prose; the reminder to finish
    /// its own task rides on what it reads of the child (`tasks.read`,
    /// `tasks.wait`): only for a child with a result whose parent is open.
    #[tokio::test]
    async fn a_parent_reading_its_child_s_result_is_reminded_to_finish() {
        let app = test_state("admin", vec![test_device("d1", "token")]);
        for (name, parent_state, child_state, reminded) in [
            (
                "an open parent, a finished child",
                TaskState::Working,
                TaskState::Done,
                true,
            ),
            (
                "an ended parent",
                TaskState::Cancelled,
                TaskState::Done,
                false,
            ),
            (
                "a child still working",
                TaskState::Working,
                TaskState::Working,
                false,
            ),
        ] {
            let parent = app.tasks.insert_for_test(&child(parent_state, None)).await;
            let id = app
                .tasks
                .insert_for_test(&Task {
                    parent: Some(parent),
                    ..child(child_state, Some("built"))
                })
                .await;
            let answer =
                crate::mcp::tools::with_reminder(&app, serde_json::json!({ "task_id": id.0 }), &id)
                    .await;
            assert_eq!(
                answer.get("when_finished").is_some(),
                reminded,
                "{name}: {answer}"
            );
        }
        let line = message(&app, &child(TaskState::Done, Some("built"))).await;
        assert!(
            !line.contains("t_") && !line.contains("tasks.complete"),
            "{line}"
        );
    }

    /// A child reaching each reported state, its parent session idle or in
    /// its turn: what the parent is told, once.
    #[tokio::test]
    async fn a_parent_is_told_once_and_only_when_its_turn_is_over() {
        let parent = NoticeTarget::Session {
            agent_id: "opencode".into(),
            asid: "ses_parent".into(),
        };
        for (state, summary, parent_busy, told) in [
            (
                TaskState::Done,
                Some("built"),
                false,
                Some("mini finished: built"),
            ),
            (
                TaskState::Cancelled,
                None,
                false,
                Some("mini could not finish: it was cancelled."),
            ),
            (
                TaskState::Waiting,
                Some("which branch?"),
                false,
                Some("mini needs an answer: which branch?"),
            ),
            // Mid-turn (inside a tasks.wait): nothing is sent; the wait answers it.
            (TaskState::Done, Some("built"), true, None),
        ] {
            let app = test_state("admin", vec![test_device("d1", "token")]);
            let agent = FakeAgent::new("opencode").with_sessions(&[("ses_parent", 1)]);
            let prompts = agent.prompts.clone();
            app.agent_runtime.attach_for_test(agent.manager()).await;
            if parent_busy {
                app.tasks
                    .follow(
                        &app,
                        &AgentDomainEvent::StatusChanged {
                            asid: AgentSessionId("ses_parent".into()),
                            status: AgentSessionStatus::Busy,
                            error: None,
                            seq: 1,
                        },
                    )
                    .await;
            }
            let id = app.tasks.insert_for_test(&child(state, summary)).await;
            app.tasks.notify(&id, &parent).await;
            // A second pass -- or a restart, which reads the same record --
            // tells nothing more.
            deliver(&app).await;
            deliver(&app).await;
            let sent = prompts.lock().unwrap().clone();
            assert_eq!(
                sent,
                told.map(str::to_owned).into_iter().collect::<Vec<_>>(),
                "{state:?}"
            );
            if parent_busy {
                // The wait that answered it marks it told.
                app.tasks.told(&id, state).await;
                assert!(app.tasks.pending_notices(0, 10).await.unwrap().is_empty());
            }
        }
    }

    /// A parent that ended (the owner cancelled it) or a session that is gone
    /// is never told -- and the row is resolved, not left to block newer ones.
    #[tokio::test]
    async fn an_ended_parent_or_a_gone_session_is_not_told_and_does_not_wait() {
        let app = test_state("admin", vec![test_device("d1", "token")]);
        let agent = FakeAgent::new("opencode").with_sessions(&[("ses_parent", 1)]);
        let prompts = agent.prompts.clone();
        app.agent_runtime.attach_for_test(agent.manager()).await;
        let cancelled = app
            .tasks
            .insert_for_test(&child(TaskState::Cancelled, None))
            .await;
        for (parent, asid) in [(Some(cancelled), "ses_parent"), (None, "ses_gone")] {
            let id = app
                .tasks
                .insert_for_test(&Task {
                    parent,
                    ..child(TaskState::Done, Some("built"))
                })
                .await;
            let target = NoticeTarget::Session {
                agent_id: "opencode".into(),
                asid: asid.into(),
            };
            app.tasks.notify(&id, &target).await;
        }
        deliver(&app).await;
        assert!(prompts.lock().unwrap().is_empty());
        assert!(
            app.tasks.pending_notices(0, 10).await.unwrap().is_empty(),
            "resolved"
        );
    }

    /// A second question after the first was answered is told too: what was
    /// told is the child's move, not just its state.
    #[tokio::test]
    async fn a_second_question_is_told_again() {
        let app = test_state("admin", vec![test_device("d1", "token")]);
        let agent = FakeAgent::new("opencode").with_sessions(&[("ses_parent", 1)]);
        let prompts = agent.prompts.clone();
        app.agent_runtime.attach_for_test(agent.manager()).await;
        let id = app
            .tasks
            .insert_for_test(&child(TaskState::Waiting, Some("which branch?")))
            .await;
        let parent = NoticeTarget::Session {
            agent_id: "opencode".into(),
            asid: "ses_parent".into(),
        };
        app.tasks.notify(&id, &parent).await;
        deliver(&app).await;
        for (to, summary) in [
            (TaskState::Working, None),
            (TaskState::Waiting, Some("which remote?")),
        ] {
            let change = crate::tasks::domain::TaskChange {
                to,
                source: "test".into(),
                summary: summary.map(Into::into),
                ..Default::default()
            };
            app.tasks.move_to(&id, change).await.unwrap();
        }
        deliver(&app).await;
        assert_eq!(
            prompts.lock().unwrap().clone(),
            [
                "mini needs an answer: which branch?",
                "mini needs an answer: which remote?"
            ]
        );
    }

    /// While a child works, its waiting parent's progress says so; once
    /// the child's end is told, the line goes.
    #[tokio::test]
    async fn a_waiting_parent_shows_whom_it_waits_for_until_it_is_told() {
        let app = test_state("admin", vec![test_device("d1", "token")]);
        let agent = FakeAgent::new("opencode").with_sessions(&[("ses_parent", 1)]);
        app.agent_runtime.attach_for_test(agent.manager()).await;
        let parent = app
            .tasks
            .insert_for_test(&Task {
                binding: TaskBinding::AgentSession {
                    agent_id: "opencode".into(),
                    asid: "ses_parent".into(),
                },
                ..child(TaskState::IdleUnconfirmed, None)
            })
            .await;
        let id = app
            .tasks
            .insert_for_test(&Task {
                parent: Some(parent.clone()),
                ..child(TaskState::Working, None)
            })
            .await;
        let progress = |app: AppState, id: TaskId| async move {
            let task = app.tasks.task(&id).await.unwrap().unwrap();
            app.tasks.present(&task).await.progress
        };
        let working = app.tasks.task(&id).await.unwrap().unwrap();
        app.tasks.waits_on(&parent, &working).await;
        assert_eq!(
            progress(app.clone(), parent.clone()).await.as_deref(),
            Some("Waiting for mini · under a minute")
        );
        let done = crate::tasks::domain::TaskChange {
            to: TaskState::Done,
            source: "test".into(),
            ..Default::default()
        };
        app.tasks.move_to(&id, done).await.unwrap();
        app.tasks.told(&id, TaskState::Done).await;
        assert_eq!(progress(app.clone(), parent).await, None);
    }

    /// Text the child wrote reaches the parent as one plain line that
    /// starts with who is speaking; a pane whose agent is gone is never
    /// typed into, and that delivery is given up, not retried.
    #[tokio::test]
    async fn what_a_parent_is_told_is_one_plain_line_and_never_reaches_a_shell() {
        let app = test_state("admin", vec![test_device("d1", "token")]);
        let agent = FakeAgent::new("opencode").with_sessions(&[("ses_parent", 1)]);
        let prompts = agent.prompts.clone();
        app.agent_runtime.attach_for_test(agent.manager()).await;
        let hostile = Task {
            binding: TaskBinding::Peer {
                peer_id: "peer-x".into(),
                peer_server_id: "srv-x".into(),
                remote_task_id: "t_r".into(),
                peer_name: "/evil".into(),
            },
            ..child(
                TaskState::Done,
                Some("ok\r\n/exit\u{1b}[2J\u{1b}]0;title\u{7}\ttouch pwned\u{9b}"),
            )
        };
        let id = app.tasks.insert_for_test(&hostile).await;
        let parent = NoticeTarget::Session {
            agent_id: "opencode".into(),
            asid: "ses_parent".into(),
        };
        app.tasks.notify(&id, &parent).await;
        deliver(&app).await;
        assert_eq!(
            prompts.lock().unwrap().clone(),
            ["evil finished: ok /exit touch pwned"]
        );

        // A pane delegation with no launched job recorded (an older binding,
        // or a launch whose job was not found).
        let pane = app
            .tasks
            .insert_for_test(&Task {
                binding: TaskBinding::Pane {
                    session_id: "default".into(),
                    pane_id: "%9".into(),
                    tab_id: None,
                    shell_pid: None,
                    agent_id: Some("claude".into()),
                    agent_job: None,
                    model: None,
                    variant: None,
                    agent_session_id: None,
                },
                ..child(TaskState::IdleUnconfirmed, None)
            })
            .await;
        let target = NoticeTarget::Pane {
            session_id: "default".into(),
            pane_id: "%9".into(),
        };
        // Nothing typed, ever: never a guess at what holds the pane, so it is
        // given up at once, recent or not.
        for (age_ms, pending) in [(0, 0), (2 * 60 * 60 * 1000, 0)] {
            let id = app
                .tasks
                .insert_for_test(&Task {
                    parent: Some(pane.clone()),
                    updated_ms: now_ms() - age_ms,
                    ..child(TaskState::Done, Some("built"))
                })
                .await;
            app.tasks.notify(&id, &target).await;
            assert_eq!(deliver(&app).await, 0);
            let left = app.tasks.pending_notices(0, 10).await.unwrap();
            assert_eq!(
                left.iter().filter(|(task, _)| task.id == id).count(),
                pending,
                "{age_ms}"
            );
        }
    }

    #[tokio::test]
    async fn barrier_group_holds_until_all_siblings_settle_then_wakes_parent_once() {
        let app = test_state("admin", vec![test_device("d1", "token")]);
        let agent = FakeAgent::new("opencode").with_sessions(&[("ses_parent", 1)]);
        let prompts = agent.prompts.clone();
        app.agent_runtime.attach_for_test(agent.manager()).await;
        let parent = NoticeTarget::Session {
            agent_id: "opencode".into(),
            asid: "ses_parent".into(),
        };

        let first = app
            .tasks
            .insert_for_test(&child(TaskState::Done, Some("lint passed")))
            .await;
        let second = app
            .tasks
            .insert_for_test(&child(TaskState::Working, None))
            .await;
        app.tasks
            .notify_with_barrier(&first, &parent, Some("verify-batch"))
            .await;
        app.tasks
            .notify_with_barrier(&second, &parent, Some("verify-batch"))
            .await;

        // First task finished, second still working: parent must NOT be woken yet.
        assert_eq!(deliver(&app).await, 0);
        assert!(prompts.lock().unwrap().is_empty());

        // Second task settles: parent wakes ONCE with both summaries consolidated.
        app.tasks
            .complete(
                &second,
                "tests passed",
                crate::tasks::service::Outcome::Done,
            )
            .await
            .unwrap();
        assert_eq!(deliver(&app).await, 2);
        {
            let sent = prompts.lock().unwrap();
            assert_eq!(
                sent.len(),
                1,
                "expected single consolidated wakeup: {sent:?}"
            );
            let line = &sent[0];
            assert!(
                line.contains("Parallel batch \"verify-batch\" settled (2/2):"),
                "{line}"
            );
            assert!(line.contains("lint passed"), "{line}");
            assert!(line.contains("tests passed"), "{line}");
        }

        // Subsequent passes do not re-notify.
        assert_eq!(deliver(&app).await, 0);
        assert!(app.tasks.pending_notices(0, 10).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn barrier_group_surfaces_waiting_child_immediately() {
        let app = test_state("admin", vec![test_device("d1", "token")]);
        let agent = FakeAgent::new("opencode").with_sessions(&[("ses_parent", 1)]);
        let prompts = agent.prompts.clone();
        app.agent_runtime.attach_for_test(agent.manager()).await;
        let parent = NoticeTarget::Session {
            agent_id: "opencode".into(),
            asid: "ses_parent".into(),
        };

        let blocked = app
            .tasks
            .insert_for_test(&child(TaskState::Waiting, Some("need API key")))
            .await;
        let running = app
            .tasks
            .insert_for_test(&child(TaskState::Working, None))
            .await;
        app.tasks
            .notify_with_barrier(&blocked, &parent, Some("deploy-batch"))
            .await;
        app.tasks
            .notify_with_barrier(&running, &parent, Some("deploy-batch"))
            .await;

        // Waiting child surfaces right away so the batch never deadlocks on user input.
        assert_eq!(deliver(&app).await, 1);
        let sent = prompts.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains("need API key"), "{sent:?}");
    }
}
