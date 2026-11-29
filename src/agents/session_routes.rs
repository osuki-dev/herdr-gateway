//! Agent HTTP routes on terminal sessions: the agent event history, a pane's
//! approval menu, and the refusals of what this gateway no longer does --
//! start, prompt, focus or list agents in terminal panes. Agents run as agent
//! sessions (ACP and the native adapters); a user can still run any agent CLI
//! by hand in a terminal.

use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};

use super::agent_events;
use super::approvals;
use crate::{
    api_error, approval_data, content_envelope, find_session, interrupt_pane, native,
    pane_agent_and_root, platform::i18n, read_pane_approval, require_device, send_pane_keys,
    ApiResult, AppState, SessionConfig,
};

/// How long a menu is given to react to an answer before it is read back.
const SUBMIT_KEYPRESS_DELAY: std::time::Duration = std::time::Duration::from_millis(150);

/// How a client answers a pending approval: by option number, or by what the
/// answer means. `fingerprint` is optimistic concurrency -- send back the one
/// the approval was read with and a menu that changed underneath rejects the
/// answer instead of taking it.
#[derive(Deserialize)]
pub(crate) struct AnswerApprovalBody {
    #[serde(default)]
    pub(crate) option: Option<u32>,
    #[serde(default)]
    pub(crate) decision: Option<String>,
    #[serde(default)]
    pub(crate) fingerprint: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct AgentEventsQuery {
    /// The highest `seq` the client already has. Absent means "everything you
    /// still hold", which is what a phone opening a server cold asks for.
    #[serde(default)]
    pub(crate) since: Option<u64>,
}

pub fn mount(router: Router<AppState>) -> Router<AppState> {
    router
        .route("/api/agents/catalog", get(agents_catalog))
        .route(
            "/api/sessions/{session_id}/agent-events",
            get(session_agent_events),
        )
        .route(
            "/api/sessions/{session_id}/tasks",
            post(pane_agents_unsupported),
        )
        .route(
            "/api/sessions/{session_id}/spawn",
            post(pane_agents_unsupported),
        )
        .route(
            "/api/sessions/{session_id}/agents/spawn",
            post(pane_agents_unsupported),
        )
        .route(
            "/api/sessions/{session_id}/agents/{pane_id}/interrupt",
            post(interrupt_pane),
        )
        .route("/api/sessions/{session_id}/agents", get(agents))
        .route(
            "/api/sessions/{session_id}/agents/{target}",
            get(pane_agents_unsupported),
        )
        .route(
            "/api/sessions/{session_id}/agents/{target}/focus",
            post(pane_agents_unsupported),
        )
        .route(
            "/api/sessions/{session_id}/agents/{target}/send",
            post(pane_agents_unsupported),
        )
        .route(
            "/api/sessions/{session_id}/agents/{target}/skill",
            post(pane_agents_unsupported),
        )
        .route(
            "/api/sessions/{session_id}/panes/{pane_id}/approval",
            get(pane_approval).post(answer_pane_approval),
        )
}

/// The refusal of a pane-agent operation: `501 feature_unsupported`, the code
/// Apps read as "this gateway does not do that" rather than as an outage to
/// retry. Nothing is created or typed.
pub(crate) fn pane_agents_gone() -> (StatusCode, Json<Value>) {
    api_error(
        StatusCode::NOT_IMPLEMENTED,
        "feature_unsupported",
        "This gateway no longer starts or drives agents in terminal panes; start an agent \
         session instead. Any agent CLI can still be run by hand in a terminal.",
    )
}

/// Starting a task or an agent in a pane, prompting, focusing, reading or
/// running a skill of a pane agent: all refused with [`pane_agents_gone`],
/// after the caller is authenticated.
async fn pane_agents_unsupported(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    require_device(&state, &headers)?;
    Err(pane_agents_gone())
}

/// The terminal agents a phone could once start in a pane. None now: the list
/// stays (an older App reads it) and is empty, so no picker offers an agent
/// that cannot start, and no client retries a failed read.
pub(crate) async fn agents_catalog(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    require_device(&state, &headers)?;
    Ok(Json(json!({
        "agents": [],
        "default_startup_timeout_ms": crate::agents::tasks::DEFAULT_AGENT_START_TIMEOUT_MS
    })))
}

/// What the agents in this session did recently, oldest first.
///
/// For the app's "while you were away" digest: a phone that was off the network
/// for an hour has, at best, a stack of notifications it cannot order and, at
/// worst, none at all. This answers with the transitions themselves, so the
/// digest is built from what happened rather than from what was delivered.
///
/// Memory only and bounded, so `missed` is a real answer rather than an
/// embarrassment: it says the ring rolled past the caller's `since`, and a
/// client that knows its digest is partial can say so instead of implying a
/// complete account.
pub(crate) async fn session_agent_events(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Query(query): Query<AgentEventsQuery>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    require_device(&state, &headers)?;
    find_session(&state.config, &session_id)?;
    let log = state.agent_events.lock().map_err(|_| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "agent_events_lock_failed",
            "failed to read recent agent activity",
        )
    })?;
    let events = log.since(&session_id, query.since);
    Ok(Json(json!({
        "session_id": session_id,
        "since": query.since,
        "events": events.iter().map(agent_events::AgentEvent::to_json).collect::<Vec<_>>(),
        // What to send as `since` next time, whether or not this answer was
        // empty, so a client polling an idle session does not walk backwards.
        "next_since": log.latest_seq(&session_id),
        "missed": log.missed(&session_id, query.since),
        "capacity": agent_events::RING_CAPACITY,
    })))
}

/// The agents running in this session's panes, as the terminal backend
/// reports them: none on herdr-core, which runs terminals only. Kept so an
/// older App's list reads succeed and show no agent rows.
pub(crate) async fn agents(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    require_device(&state, &headers)?;
    let session = find_session(&state.config, &session_id)?;
    Ok(Json(
        crate::backend_agent_list(session)
            .await
            .map_err(crate::backend_api_error)?,
    ))
}

/// Whether the pane is blocked on a permission menu, and what it is asking.
///
/// Deliberately its own endpoint rather than a part. `docs/content-model.md`
/// keeps the part set closed and gives approvals a part type only in v2; until
/// then this carries the same information without spending the closed set on
/// it, and without a client having to poll the transcript to learn that the
/// agent is waiting.
pub(crate) async fn pane_approval(
    State(state): State<AppState>,
    Path((session_id, pane_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    require_device(&state, &headers)?;
    let session = find_session(&state.config, &session_id)?.clone();

    // An agent that reports its approvals is believed over the screen: a menu
    // read off a terminal can only ever be the last frame drawn, and a protocol
    // says outright whether it is still waiting and on which request.
    let (agent, root) = pane_agent_and_root(&session, &pane_id).await;
    if let Some(adapter) = native::adapter_for(agent.as_deref()) {
        // Only when an endpoint is configured: an adapter with nothing behind
        // it must leave the pane on the drawn-menu path rather than answering
        // "idle" for a pane that is in fact blocked.
        if native::endpoint(adapter).is_some() {
            let pending = native::pending(adapter, root.as_deref(), i18n::current()).await;
            return Ok(Json(content_envelope(native_approval_data(
                &session_id,
                &pane_id,
                agent.as_deref(),
                pending.as_ref(),
            ))));
        }
    }

    let (agent, approval) = read_pane_approval(&session, &pane_id).await?;
    Ok(Json(content_envelope(approval_data(
        &session_id,
        &pane_id,
        agent.as_deref(),
        approval.as_ref(),
        "menu",
    ))))
}

/// Answer the menu the pane is blocked on.
///
/// The answer is named by option number or by decision (`allow`,
/// `allow_always`, `deny`), never by keystroke: which keys move an agent's
/// cursor is exactly the detail a client should not have to know, and having to
/// know it is what makes raw `send-keys` the fallback path rather than the one
/// a client reaches for.
pub(crate) async fn answer_pane_approval(
    State(state): State<AppState>,
    Path((session_id, pane_id)): Path<(String, String)>,
    headers: HeaderMap,
    Json(body): Json<AnswerApprovalBody>,
) -> ApiResult<Json<Value>> {
    require_device(&state, &headers)?;
    let session = find_session(&state.config, &session_id)?.clone();

    // An agent that reports its approvals is answered through its protocol
    // rather than through its keyboard. Naming the request by id is what makes
    // that strictly safer: there is no cursor to walk, and a request that was
    // resolved between the read and the answer is refused by the agent instead
    // of being answered blind by whatever the menu was redrawn into.
    if let Some(answered) = answer_native_approval(&session, &session_id, &pane_id, &body).await? {
        return Ok(Json(answered));
    }

    let (agent, pending) = read_pane_approval(&session, &pane_id).await?;
    let Some(pending) = pending else {
        return Err(api_error(
            StatusCode::CONFLICT,
            "approval_not_pending",
            "the pane is not waiting on an approval",
        ));
    };
    // The phone may be acting on a notification from a minute ago. A
    // fingerprint mismatch means the agent has moved on to a different
    // question, and answering that one blind is exactly what must not happen.
    if let Some(expected) = body.fingerprint.as_deref() {
        if expected != pending.fingerprint {
            return Err(api_error(
                StatusCode::CONFLICT,
                "approval_changed",
                "the pane is waiting on a different approval",
            ));
        }
    }

    let index = match (body.option, body.decision.as_deref()) {
        (Some(index), _) => index,
        (None, Some(name)) => {
            let decision = match name {
                "allow" => approvals::Decision::Allow,
                "allow_always" => approvals::Decision::AllowAlways,
                "deny" => approvals::Decision::Deny,
                _ => {
                    return Err(api_error(
                        StatusCode::BAD_REQUEST,
                        "invalid_decision",
                        "decision must be allow, allow_always, or deny",
                    ))
                }
            };
            pending
                .option_for(decision)
                .map(|option| option.index)
                .ok_or_else(|| {
                    api_error(
                        StatusCode::CONFLICT,
                        "decision_unavailable",
                        "this approval offers no option with that meaning",
                    )
                })?
        }
        (None, None) => {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "invalid_answer",
                "answer with an option number or a decision",
            ))
        }
    };
    let answered = pending
        .option(index)
        .ok_or_else(|| {
            api_error(
                StatusCode::BAD_REQUEST,
                "invalid_option",
                "this approval has no option with that number",
            )
        })?
        .clone();
    let keys = pending.keys_for(index).ok_or_else(|| {
        api_error(
            StatusCode::BAD_REQUEST,
            "invalid_option",
            "this approval has no option with that number",
        )
    })?;

    send_pane_keys(&session, &pane_id, &keys).await?;

    // Some menus act on the digit; some want it confirmed afterwards. From out
    // here the two look identical, so the confirm is deferred and only sent
    // when the same menu is demonstrably still standing -- the lesson from
    // following a pasted prompt with Enter, where the two raced.
    let mut sent = keys;
    tokio::time::sleep(SUBMIT_KEYPRESS_DELAY).await;
    let mut after = read_pane_approval(&session, &pane_id)
        .await
        .map(|(_, approval)| approval)
        .unwrap_or_default();
    if after
        .as_ref()
        .is_some_and(|approval| approval.fingerprint == pending.fingerprint)
    {
        send_pane_keys(&session, &pane_id, &["Enter".to_string()]).await?;
        sent.push("Enter".into());
        tokio::time::sleep(SUBMIT_KEYPRESS_DELAY).await;
        after = read_pane_approval(&session, &pane_id)
            .await
            .map(|(_, approval)| approval)
            .unwrap_or_default();
    }
    let resolved = after
        .as_ref()
        .is_none_or(|approval| approval.fingerprint != pending.fingerprint);

    let mut data = approval_data(
        &session_id,
        &pane_id,
        agent.as_deref(),
        after.as_ref(),
        "menu",
    );
    if let Some(object) = data.as_object_mut() {
        object.insert("resolved".into(), json!(resolved));
        object.insert("sent_keys".into(), json!(sent));
        object.insert(
            "answered".into(),
            json!({
                "fingerprint": pending.fingerprint,
                "index": answered.index,
                "decision": answered.decision.as_str(),
            }),
        );
    }
    Ok(Json(content_envelope(data)))
}

/// The same payload for a pane whose agent reports its approvals.
///
/// One shape, two sources: `approval` carries the request the client answers,
/// and only the fields a protocol can honestly fill in. There is no cursor, so
/// no option is `selected`; the identity is the agent's own request id rather
/// than a fingerprint of the drawn text, because the agent guarantees it.
pub(crate) fn native_approval_data(
    session_id: &str,
    pane_id: &str,
    agent: Option<&str>,
    pending: Option<&native::NativeApproval>,
) -> Value {
    json!({
        "session_id": session_id,
        "pane_id": pane_id,
        "state": if pending.is_some() { "pending" } else { "idle" },
        "approval": pending.map(|pending| {
            let request = &pending.request;
            json!({
                "approval_id": request.id,
                "fingerprint": request.id,
                "prompt": request.prompt,
                "tool": request.tool,
                "context": request.context,
                "options": request
                    .options
                    .iter()
                    .map(|option| json!({
                        "index": option.index,
                        "label": option.label,
                        "decision": option.decision,
                    }))
                    .collect::<Vec<Value>>(),
            })
        }),
        "pane": {
            "pane_id": pane_id,
            "agent": agent,
            "approvals": "protocol",
        },
    })
}

/// Answer a pane's approval through the agent's own protocol, when it has one.
///
/// `Ok(None)` means this pane has no native source -- no adapter, no configured
/// endpoint, or nothing pending there -- and the caller falls through to the
/// drawn-menu path. Nothing here can make a pane unanswerable.
async fn answer_native_approval(
    session: &SessionConfig,
    session_id: &str,
    pane_id: &str,
    body: &AnswerApprovalBody,
) -> ApiResult<Option<Value>> {
    let (agent, root) = pane_agent_and_root(session, pane_id).await;
    let Some(adapter) = native::adapter_for(agent.as_deref()) else {
        return Ok(None);
    };
    if native::endpoint(adapter).is_none() {
        return Ok(None);
    }
    // Past this point the protocol is the authority, and a pane it says is not
    // waiting is not answered by keystroke either: the menu still on the screen
    // is the last frame of one that has already been resolved.
    let Some(pending) = native::pending(adapter, root.as_deref(), i18n::current()).await else {
        return Err(api_error(
            StatusCode::CONFLICT,
            "approval_not_pending",
            "the pane is not waiting on an approval",
        ));
    };

    // A protocol names its answers, so an option number is read off the part
    // the client was shown rather than off a cursor the agent moved.
    let decision = match (body.decision.as_deref(), body.option) {
        (Some(name), _) => decision_named(name)?,
        (None, Some(index)) => pending
            .request
            .options
            .iter()
            .find(|option| option.index == index)
            .map(|option| decision_named(option.decision))
            .transpose()?
            .ok_or_else(|| {
                api_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_option",
                    "this approval has no option with that number",
                )
            })?,
        (None, None) => {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "invalid_answer",
                "answer with an option number or a decision",
            ))
        }
    };
    let accepted = native::answer(&pending, decision).await.unwrap_or(false);
    if !accepted {
        return Err(api_error(
            StatusCode::CONFLICT,
            "approval_changed",
            "the agent no longer has that request pending",
        ));
    }

    let mut data = approval_data(session_id, pane_id, agent.as_deref(), None, "protocol");
    if let Some(object) = data.as_object_mut() {
        object.insert("resolved".into(), json!(true));
        // No keystrokes were sent, and saying so is how a client can tell the
        // two paths apart without the wire naming either agent's protocol.
        object.insert("sent_keys".into(), json!([] as [String; 0]));
        object.insert(
            "answered".into(),
            json!({
                "approval_id": pending.request.id,
                "decision": decision.as_str(),
            }),
        );
    }
    Ok(Some(content_envelope(data)))
}

/// The decision a client named, or a 400.
fn decision_named(name: &str) -> ApiResult<approvals::Decision> {
    match name {
        "allow" => Ok(approvals::Decision::Allow),
        "allow_always" => Ok(approvals::Decision::AllowAlways),
        "deny" => Ok(approvals::Decision::Deny),
        _ => Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_decision",
            "decision must be allow, allow_always, or deny",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::*;

    #[test]
    fn blocked_agent_event_creates_one_notification() {
        let event = json!({
            "event": "pane.agent_status_changed",
            "data": {
                "type": "pane.agent_status_changed",
                "pane_id": "w1:p2",
                "workspace_id": "w1",
                "display_agent": "Codex",
                "agent_status": "blocked"
            }
        });
        let mut statuses = HashMap::new();
        let notice = notification_for_agent_status_event(
            &event,
            &mut statuses,
            "server-1",
            "Studio",
            "default",
        )
        .unwrap();
        let notification = notice.render(Locale::En);
        assert_eq!(notification.title, "Agent blocked · Studio");
        assert_eq!(notification.body, "Codex needs your input.");
        assert_eq!(notification.data["type"], "agent.blocked");
        assert_eq!(notification.data["url"], "/servers/server-1");
        // The same transition, said to a phone that reads Chinese. The name the
        // agent goes by is not translated -- it is a name.
        let chinese = notice.render(Locale::ZhTw);
        assert_eq!(chinese.title, "代理程式等待中 · Studio");
        assert_eq!(chinese.body, "Codex 需要你的輸入。");
        assert_eq!(chinese.data["type"], "agent.blocked");
        assert_eq!(chinese.data["url"], "/servers/server-1");
        assert!(notification_for_agent_status_event(
            &event,
            &mut statuses,
            "server-1",
            "Studio",
            "default",
        )
        .is_none());
    }

    #[test]
    fn working_to_idle_creates_completion_notification() {
        let mut statuses = HashMap::from([("w1:p2".into(), "working".into())]);
        let event = json!({
            "event": "pane.agent_status_changed",
            "data": {
                "pane_id": "w1:p2",
                "agent": "codex",
                "agent_status": "idle"
            }
        });
        let notice = notification_for_agent_status_event(
            &event,
            &mut statuses,
            "server-1",
            "Studio",
            "default",
        )
        .unwrap();
        let notification = notice.render(Locale::En);
        assert_eq!(notification.title, "Agent done · Studio");
        assert_eq!(notification.body, "codex finished running.");
        assert_eq!(notification.data["type"], "agent.completed");
        assert_eq!(notification.data["pane_id"], "w1:p2");
        let chinese = notice.render(Locale::ZhTw);
        assert_eq!(chinese.title, "代理程式已完成 · Studio");
        assert_eq!(chinese.body, "codex 已執行完畢。");
    }

    #[test]
    fn a_temporary_idle_does_not_send_a_completion_push() {
        let pane = "w1:p2";
        let now = Instant::now();
        let mut gate = CompletionGate::default();
        let mut statuses = HashMap::from([(pane.to_owned(), "idle".to_owned())]);
        let present = std::collections::HashSet::from([pane.to_owned()]);
        let notice = notification_for_transition(
            &AgentTransition {
                pane_id: pane.to_owned(),
                agent: Some("codex".to_owned()),
                from: Some("working".to_owned()),
                to: "idle".to_owned(),
            },
            "server-1",
            "Studio",
            "default",
        );
        assert!(gate.observe(pane, "idle", notice, now).is_none());
        assert!(gate
            .ready(&statuses, &present, now + COMPLETION_GRACE / 2)
            .is_empty());

        statuses.insert(pane.to_owned(), "working".to_owned());
        gate.observe(pane, "working", None, now + COMPLETION_GRACE / 2);
        assert!(gate
            .ready(&statuses, &present, now + COMPLETION_GRACE)
            .is_empty());
    }

    #[test]
    fn stable_idle_is_confirmed_once_and_a_quick_second_cycle_is_suppressed() {
        let pane = "w1:p2";
        let now = Instant::now();
        let mut gate = CompletionGate::default();
        let mut statuses = HashMap::from([(pane.to_owned(), "idle".to_owned())]);
        let present = std::collections::HashSet::from([pane.to_owned()]);
        let transition = AgentTransition {
            pane_id: pane.to_owned(),
            agent: Some("codex".to_owned()),
            from: Some("working".to_owned()),
            to: "idle".to_owned(),
        };
        let notice = || notification_for_transition(&transition, "server-1", "Studio", "default");
        gate.observe(pane, "idle", notice(), now);
        assert!(gate
            .ready(
                &statuses,
                &present,
                now + COMPLETION_GRACE - Duration::from_secs(1)
            )
            .is_empty());
        assert_eq!(
            gate.ready(&statuses, &present, now + COMPLETION_GRACE)
                .len(),
            1
        );
        assert!(gate
            .ready(&statuses, &present, now + COMPLETION_GRACE)
            .is_empty());

        statuses.insert(pane.to_owned(), "working".to_owned());
        gate.observe(
            pane,
            "working",
            None,
            now + COMPLETION_GRACE + Duration::from_secs(1),
        );
        statuses.insert(pane.to_owned(), "idle".to_owned());
        gate.observe(
            pane,
            "idle",
            notice(),
            now + COMPLETION_GRACE + Duration::from_secs(2),
        );
        assert!(gate
            .ready(
                &statuses,
                &present,
                now + COMPLETION_GRACE * 2 + Duration::from_secs(2)
            )
            .is_empty());
    }

    #[test]
    fn missing_pane_cancels_a_pending_completion() {
        let pane = "w1:p2";
        let now = Instant::now();
        let mut gate = CompletionGate::default();
        let statuses = HashMap::from([(pane.to_owned(), "idle".to_owned())]);
        let notice = notification_for_transition(
            &AgentTransition {
                pane_id: pane.to_owned(),
                agent: None,
                from: Some("working".to_owned()),
                to: "idle".to_owned(),
            },
            "server-1",
            "Studio",
            "default",
        );
        gate.observe(pane, "idle", notice, now);
        assert!(gate
            .ready(
                &statuses,
                &std::collections::HashSet::new(),
                now + COMPLETION_GRACE
            )
            .is_empty());
        assert!(gate.pending.is_empty());
    }

    /// The agent's name goes where the sentence wants it, not where the English
    /// happened to put it.
    ///
    /// The old body was `format!("{name} {tail}")` over fragments like "needs
    /// your input.", which fixes the name to the front of the sentence in every
    /// language there will ever be. A whole format string per locale is what
    /// makes the slot movable, and an agent that reports no name at all gets the
    /// reader's own word for one rather than the English "Agent".
    #[test]
    fn a_push_names_the_agent_from_a_slot_and_not_from_a_concatenation() {
        let event = json!({
            "event": "pane.agent_status_changed",
            "data": { "pane_id": "w1:p9", "agent": "   ", "agent_status": "blocked" }
        });
        let mut statuses = HashMap::new();
        let notice =
            notification_for_agent_status_event(&event, &mut statuses, "s", "", "default").unwrap();
        assert_eq!(notice.agent_name, None);
        // No server label, so the title is the heading on its own.
        assert_eq!(notice.render(Locale::En).title, "Agent blocked");
        assert_eq!(notice.render(Locale::En).body, "Agent needs your input.");
        assert_eq!(notice.render(Locale::ZhTw).title, "代理程式等待中");
        assert!(notice.render(Locale::ZhTw).body.ends_with("需要你的輸入。"));
        assert!(notice.render(Locale::ZhTw).body.starts_with("代理程式"));
    }

    #[test]
    fn an_approval_push_says_that_something_needs_answering_and_never_what() {
        // The whole privacy rule for notifications, asserted end to end on a
        // real menu: the agent quoted the command in its own option label, and
        // none of it may reach Expo.
        let approval = approvals::detect(include_str!(
            "../../tests/fixtures/approval-claude-bash.txt"
        ))
        .expect("the fixture is a pending approval");
        let notice = approval_notification(
            "server-1", "Studio", "default", "wM:p1", "claude", &approval,
        );
        let notification = notice.render(Locale::En);
        assert_eq!(notification.title, "Approval needed · Studio");
        assert_eq!(notification.body, "claude is waiting for your approval.");
        assert_eq!(notification.data["type"], "approval.pending");
        assert_eq!(notification.data["pane_id"], "wM:p1");
        // The category the client registered its approve/deny actions under,
        // and which of them this menu offers.
        assert_eq!(notification.data["categoryId"], "approval");
        assert_eq!(notification.data["options"][0]["decision"], "allow");
        assert_eq!(notification.data["options"][2]["decision"], "deny");
        assert_eq!(notification.data["fingerprint"], approval.fingerprint);
        let rendered = Value::Object(notification.data).to_string();
        assert!(!rendered.contains("npm"), "the command must not travel");
        assert!(!rendered.contains("Do you want"), "nor the question");

        // Translating the four labels the gateway wrote for itself cannot
        // weaken any of that: the words changed, whose words they are did not.
        let chinese = notice.render(Locale::ZhTw);
        assert_eq!(chinese.title, "需要核准 · Studio");
        assert_eq!(chinese.body, "claude 正在等待你的核准。");
        assert_eq!(chinese.data["options"][0]["label"], "核准");
        assert_eq!(chinese.data["options"][2]["label"], "拒絕");
        assert_eq!(
            chinese.data["options"][0]["decision"], "allow",
            "the decision is wire vocabulary and has no language"
        );
        let rendered = Value::Object(chinese.data).to_string();
        assert!(!rendered.contains("npm"), "the command must not travel");
        assert!(!rendered.contains("Do you want"), "nor the question");
    }

    #[test]
    fn the_approval_payload_carries_the_pane_and_answers_in_the_content_envelope() {
        let approval = approvals::detect(include_str!(
            "../../tests/fixtures/approval-claude-bash.txt"
        ))
        .unwrap();
        let pending = content_envelope(approval_data_menu(
            "default",
            "wM:p1",
            Some("claude"),
            Some(&approval),
        ));
        assert_eq!(pending["schema_version"], CONTENT_SCHEMA_VERSION);
        assert_eq!(pending["data"]["state"], "pending");
        assert_eq!(pending["data"]["pane"]["approvals"], "menu");
        assert_eq!(
            pending["data"]["approval"]["options"][2]["decision"],
            "deny"
        );

        // An idle pane is answered with the same shape and a null approval, so
        // a client has one code path rather than two.
        let idle = content_envelope(approval_data_menu("default", "wM:p1", Some("claude"), None));
        assert_eq!(idle["data"]["state"], "idle");
        assert!(idle["data"]["approval"].is_null());
        assert_eq!(idle["data"]["pane"]["approvals"], "menu");
    }

    #[test]
    fn first_idle_event_does_not_create_false_completion() {
        let mut statuses = HashMap::new();
        let event = json!({
            "event": "pane.agent_status_changed",
            "data": { "pane_id": "w1:p2", "agent_status": "idle" }
        });
        assert!(notification_for_agent_status_event(
            &event,
            &mut statuses,
            "server-1",
            "Studio",
            "default",
        )
        .is_none());
        assert_eq!(statuses.get("w1:p2").map(String::as_str), Some("idle"));
    }

    #[test]
    fn a_blocked_push_says_nothing_the_agent_wrote_until_the_owner_asks_it_to() {
        let approval = approvals::detect(concat!(
            "Bash command\n",
            "\n",
            "  rm -rf build/\n",
            "\n",
            "Do you want to proceed?\n",
            "❯ 1. Yes\n",
            "  2. Yes, and don't ask again for rm commands\n",
            "  3. No, and tell Claude what to do differently (esc)\n",
        ))
        .expect("the fixture draws a menu");

        let mut statuses = HashMap::new();
        let notice = notification_for_agent_status_event(
            &status_event("w1:p1", "claude", "blocked"),
            &mut statuses,
            "server-1",
            "Studio",
            "default",
        )
        .unwrap();

        // The default, and what every gateway sends until someone changes it:
        // that something needs answering, and never what.
        let plain = notice.render(Locale::En);
        assert_eq!(plain.title, "Agent blocked · Studio");
        assert_eq!(plain.body, "claude needs your input.");
        assert!(plain.data.get("question").is_none());
        assert!(!plain.body.contains("rm -rf"));

        // Opted in: the agent's own question, verbatim, plus the answers it is
        // offering. Not translated, because it is a quotation.
        let mut rich = notice.clone();
        rich.detail = Some(PushDetail::from_approval(&approval));
        let opted_in = rich.render(Locale::ZhTw);
        assert_eq!(opted_in.title, "代理程式等待中 · Studio");
        assert_eq!(opted_in.body, "Do you want to proceed?");
        assert_eq!(opted_in.data["question"], "Do you want to proceed?");
        let labels = opted_in.data["option_labels"].as_array().unwrap();
        assert_eq!(labels.len(), 3);
        assert_eq!(labels[0], "Yes");

        // A question longer than a glance is cut, and a menu with more answers
        // than a notification row shows is cut too.
        let long = approvals::Approval {
            prompt: "x".repeat(400),
            options: (1..=6)
                .map(|index| approvals::ApprovalOption {
                    index,
                    label: "y".repeat(80),
                    selected: false,
                    decision: approvals::Decision::Allow,
                })
                .collect(),
            ..approval
        };
        let detail = PushDetail::from_approval(&long);
        // Cut, and visibly cut: the ellipsis is how a reader knows there is
        // more rather than believing they have read the whole question.
        assert!(detail
            .question
            .starts_with(&"x".repeat(MAX_PUSH_QUESTION_CHARS)));
        assert!(detail.question.ends_with("..."));
        assert_eq!(detail.question.chars().count(), MAX_PUSH_QUESTION_CHARS + 3);
        assert_eq!(detail.option_labels.len(), MAX_PUSH_OPTIONS);
        assert_eq!(
            detail.option_labels[0].chars().count(),
            MAX_PUSH_OPTION_CHARS + 3
        );
    }

    #[test]
    fn rich_pushes_are_off_until_a_config_says_otherwise() {
        // The one switch that puts terminal text on a lock screen. A config
        // written before it existed must read as off, and a gateway that has
        // not been told otherwise must not start saying more than it did.
        let config = test_config("admin");
        assert!(!config.rich_agent_pushes);

        let existing = json!({
            "server_id": "s1",
            "label": "mac",
            "listen": "127.0.0.1:23847",
            "public_url": "https://example.ts.net",
            "token_hash": "abc",
            "sessions": [{ "id": "default", "label": "Default", "socket_path": "/tmp/h.sock", "backend": "herdr-core" }]
        });
        let parsed: Config = serde_json::from_value(existing.clone()).unwrap();
        assert!(!parsed.rich_agent_pushes);
        // And writing it back does not add the key, so an untouched config file
        // stays untouched.
        assert_eq!(serde_json::to_value(&parsed).unwrap(), existing);

        let mut object = existing.as_object().cloned().unwrap();
        object.insert("rich_agent_pushes".into(), json!(true));
        let opted_in: Config = serde_json::from_value(Value::Object(object)).unwrap();
        assert!(opted_in.rich_agent_pushes);
        assert_eq!(
            serde_json::to_value(&opted_in).unwrap()["rich_agent_pushes"],
            json!(true)
        );
    }
}
