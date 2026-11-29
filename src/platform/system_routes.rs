//! System self-update and restart routes (`/api/system/update`, `/api/system/restart`).
//!
//! Never stops or replaces the running Gateway in-process; validates preflight
//! conditions first, returns `202 Accepted`, waits 200 ms for the HTTP response
//! to flush, then spawns a detached CLI child (`update --channel <validated>` or
//! `restart`) with private `0600` log output. Under systemd the child runs in its
//! own transient scope (`muqun-gateway-<action>-…`), so the control-group kill of
//! the unit it restarts does not end it before its readiness check and rollback;
//! elsewhere it runs in its own session (`setsid`). See `scope`.

use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::Context as _;
use axum::body::Bytes;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

use super::http::require_pairing_manager;
use super::update::{preflight_local_update, InvalidChannelError, UpdatePreflight};
use crate::AppState;

const DETACHED_SPAWN_DELAY: Duration = Duration::from_millis(200);

#[cfg(test)]
pub(crate) trait SystemOps: Send + Sync {
    fn preflight_update(
        &self,
        channel_override: Option<&str>,
    ) -> futures::future::BoxFuture<'_, Result<UpdatePreflight, InvalidChannelError>>;
    fn preflight_restart(&self) -> anyhow::Result<()>;
    fn spawn_action(&self, args: Vec<String>) -> anyhow::Result<()>;
}

pub(crate) fn mount(router: Router<AppState>) -> Router<AppState> {
    router
        .route("/api/system/update", get(get_update).post(post_update))
        .route("/api/system/restart", post(post_restart))
}

#[derive(Deserialize)]
struct UpdateQuery {
    #[serde(default)]
    channel: Option<String>,
}

#[derive(Default, Deserialize)]
struct UpdateBody {
    #[serde(default)]
    channel: Option<String>,
    #[serde(default)]
    confirm_busy: Option<bool>,
}

#[derive(Default, Deserialize)]
struct RestartBody {
    #[serde(default)]
    confirm_busy: Option<bool>,
}

async fn run_update_preflight(
    state: &AppState,
    channel_override: Option<&str>,
) -> Result<UpdatePreflight, InvalidChannelError> {
    #[cfg(test)]
    if let Some(ops) = &state.system_ops {
        return ops.preflight_update(channel_override).await;
    }
    let _ = state;
    preflight_local_update(channel_override).await
}

async fn run_restart_preflight(state: &AppState) -> anyhow::Result<()> {
    #[cfg(test)]
    if let Some(ops) = &state.system_ops {
        return ops.preflight_restart();
    }
    let _ = state;
    tokio::task::spawn_blocking(|| super::lifecycle::preflight_restart().map(|_| ()))
        .await
        .map_err(|err| anyhow::anyhow!("restart preflight task failed: {err}"))?
}

async fn live_activity(state: &AppState) -> anyhow::Result<(usize, usize)> {
    let tasks = state
        .tasks
        .open_tasks(crate::tasks::domain::TaskFilter {
            states: Some(crate::tasks::service::OPEN_STATES.to_vec()),
            limit: 1000,
            ..Default::default()
        })
        .await?;
    let pty_sessions = state.pty_connections.active_count();
    Ok((tasks.len(), pty_sessions))
}

async fn live_activity_best_effort(state: &AppState) -> (usize, usize) {
    match live_activity(state).await {
        Ok(counts) => counts,
        Err(error) => {
            tracing::warn!(%error, "failed to count active tasks for system update status");
            (0, state.pty_connections.active_count())
        }
    }
}

struct PreparedCommand {
    exe: std::path::PathBuf,
    args: Vec<String>,
    log_file: std::fs::File,
}

fn prepare_detached_command(args: Vec<String>) -> anyhow::Result<PreparedCommand> {
    let exe = super::setup::executable_path()?;
    anyhow::ensure!(
        exe.is_file(),
        "gateway executable {} does not exist",
        exe.display()
    );
    let log_path = crate::state_dir()?.join(crate::LOG_FILE);
    let log_file = super::store::open_private_append_log(&log_path)?;
    Ok(PreparedCommand {
        exe,
        args,
        log_file,
    })
}

fn spawn_prepared_command(
    prepared: PreparedCommand,
    placement: &super::scope::Placement,
) -> anyhow::Result<tokio::process::Child> {
    let err_file = prepared
        .log_file
        .try_clone()
        .context("failed to duplicate log file descriptor")?;
    let mut direct = std::process::Command::new(&prepared.exe);
    direct.args(&prepared.args);
    let action = prepared.args.first().map_or("action", String::as_str);
    let unit = super::scope::unique_unit_name(&format!("muqun-gateway-{action}"));
    let mut command = super::scope::detached_unit(&direct, &unit, placement);
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(prepared.log_file))
        .stderr(std::process::Stdio::from(err_file));
    if placement.is_scope() {
        tracing::info!(
            "running detached `{}` as {unit}.scope",
            prepared.args.join(" ")
        );
    }
    tokio::process::Command::from(command)
        .spawn()
        .with_context(|| format!("failed to spawn {}", prepared.exe.display()))
}

struct InFlightOpClaim {
    flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl InFlightOpClaim {
    fn try_acquire(flag: &std::sync::Arc<std::sync::atomic::AtomicBool>) -> Option<Self> {
        flag.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self { flag: flag.clone() })
    }
}

impl Drop for InFlightOpClaim {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
    }
}

async fn schedule_detached_command(
    state: &AppState,
    args: Vec<String>,
    claim: InFlightOpClaim,
) -> anyhow::Result<()> {
    #[cfg(test)]
    if let Some(ops) = &state.system_ops {
        let res = ops.spawn_action(args);
        drop(claim);
        return res;
    }
    let _ = state;
    let prepared = tokio::task::spawn_blocking(move || prepare_detached_command(args))
        .await
        .map_err(|err| anyhow::anyhow!("detached command setup failed: {err}"))??;
    tokio::spawn(async move {
        let _claim = claim;
        tokio::time::sleep(DETACHED_SPAWN_DELAY).await;
        let args_desc = prepared.args.join(" ");
        match spawn_prepared_command(prepared, &super::scope::Placement::detect()) {
            Ok(mut child) => match child.wait().await {
                Ok(status) if !status.success() => {
                    tracing::warn!(
                        "detached `{args_desc}` exited with {status}; inspect {}",
                        crate::LOG_FILE
                    );
                }
                Err(error) => {
                    tracing::warn!("failed waiting on detached `{args_desc}`: {error}");
                }
                Ok(_) => {}
            },
            Err(error) => {
                tracing::error!("failed to spawn detached `{args_desc}`: {error:#}");
            }
        }
    });
    Ok(())
}

fn operation_in_progress_response() -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({
            "error": "operation_in_progress",
            "message": "another system update or restart is already in progress",
            "can_confirm": false,
        })),
    )
        .into_response()
}

fn busy_response(active_tasks: usize, active_pty_sessions: usize) -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({
            "error": "busy",
            "message": format!(
                "gateway has {active_tasks} active task(s) and {active_pty_sessions} active remote terminal session(s); confirm to proceed"
            ),
            "active_tasks": active_tasks,
            "active_pty_sessions": active_pty_sessions,
            "can_confirm": true,
        })),
    )
        .into_response()
}

fn preflight_failed_response(message: &str) -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({
            "error": "preflight_failed",
            "message": message,
            "can_confirm": false,
        })),
    )
        .into_response()
}

fn invalid_channel_response(message: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "error": "invalid_channel",
            "message": message,
            "can_confirm": false,
        })),
    )
        .into_response()
}

fn invalid_request_response() -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "error": "invalid_request",
            "message": "invalid request body",
            "can_confirm": false,
        })),
    )
        .into_response()
}

fn parse_optional_json<T: Default + serde::de::DeserializeOwned>(bytes: &[u8]) -> Option<T> {
    if bytes.is_empty() {
        return Some(T::default());
    }
    serde_json::from_slice(bytes).ok()
}

/// `GET /api/system/update`: inspect update availability, local preflight, and live activity.
async fn get_update(
    State(state): State<AppState>,
    headers: HeaderMap,
    query: Result<Query<UpdateQuery>, QueryRejection>,
) -> Response {
    if let Err(refusal) = require_pairing_manager(&state, &headers) {
        return refusal.into_response();
    }
    let Ok(Query(query)) = query else {
        return invalid_channel_response("invalid channel query parameter");
    };
    let preflight = match run_update_preflight(&state, query.channel.as_deref()).await {
        Ok(preflight) => preflight,
        Err(err) => return invalid_channel_response(&err.0),
    };
    let (active_tasks, active_pty_sessions) = live_activity_best_effort(&state).await;
    (
        StatusCode::OK,
        Json(json!({
            "current_version": preflight.current_version,
            "latest_version": preflight.latest_version,
            "update_available": preflight.update_available,
            "channel": preflight.channel.name(),
            "can_self_update": preflight.can_self_update,
            "can_restart": preflight.can_restart,
            "blocker_reason": preflight.blocker_reason,
            "release_url": preflight.release_url,
            "check_error": preflight.check_error,
            "active_tasks": active_tasks,
            "active_pty_sessions": active_pty_sessions,
        })),
    )
        .into_response()
}

/// `POST /api/system/update`: validate preflight & busy confirmation, then spawn detached updater.
async fn post_update(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    if let Err(refusal) = require_pairing_manager(&state, &headers) {
        return refusal.into_response();
    }
    let Some(body) = parse_optional_json::<UpdateBody>(&body) else {
        return invalid_request_response();
    };
    let preflight = match run_update_preflight(&state, body.channel.as_deref()).await {
        Ok(preflight) => preflight,
        Err(err) => return invalid_channel_response(&err.0),
    };
    if !preflight.can_self_update {
        let message = preflight
            .blocker_reason
            .as_deref()
            .unwrap_or("self-update preflight failed");
        return preflight_failed_response(message);
    }
    if let Some(error) = preflight.check_error.as_deref() {
        return preflight_failed_response(error);
    }
    if !preflight.update_available {
        if preflight.channel == preflight.running_channel {
            return (
                StatusCode::OK,
                Json(json!({
                    "accepted": false,
                    "status": "up_to_date",
                    "current_version": preflight.current_version,
                    "latest_version": preflight.latest_version,
                    "channel": preflight.channel.name(),
                })),
            )
                .into_response();
        }
        return preflight_failed_response(
            "no newer release is available on the selected channel; downgrades are refused",
        );
    }
    let (active_tasks, active_pty_sessions) = match live_activity(&state).await {
        Ok(counts) => counts,
        Err(error) => {
            tracing::warn!(%error, "failed to inspect active tasks before system update");
            return preflight_failed_response("failed to inspect active tasks");
        }
    };
    if (active_tasks > 0 || active_pty_sessions > 0) && !body.confirm_busy.unwrap_or(false) {
        return busy_response(active_tasks, active_pty_sessions);
    }
    let Some(claim) = InFlightOpClaim::try_acquire(&state.system_op_in_flight) else {
        return operation_in_progress_response();
    };
    let args = vec![
        "update".to_owned(),
        "--channel".to_owned(),
        preflight.channel.name().to_owned(),
    ];
    if let Err(error) = schedule_detached_command(&state, args, claim).await {
        return preflight_failed_response(&format!("{error:#}"));
    }
    (
        StatusCode::ACCEPTED,
        Json(json!({
            "accepted": true,
            "status": "updating",
            "current_version": preflight.current_version,
            "target_version": preflight.latest_version,
            "channel": preflight.channel.name(),
        })),
    )
        .into_response()
}

/// `POST /api/system/restart`: validate lifecycle preflight & busy confirmation, then spawn detached restarter.
async fn post_restart(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    if let Err(refusal) = require_pairing_manager(&state, &headers) {
        return refusal.into_response();
    }
    let Some(body) = parse_optional_json::<RestartBody>(&body) else {
        return invalid_request_response();
    };
    if let Err(error) = run_restart_preflight(&state).await {
        return preflight_failed_response(&format!("{error:#}"));
    }
    let (active_tasks, active_pty_sessions) = match live_activity(&state).await {
        Ok(counts) => counts,
        Err(error) => {
            tracing::warn!(%error, "failed to inspect active tasks before system restart");
            return preflight_failed_response("failed to inspect active tasks");
        }
    };
    if (active_tasks > 0 || active_pty_sessions > 0) && !body.confirm_busy.unwrap_or(false) {
        return busy_response(active_tasks, active_pty_sessions);
    }
    let Some(claim) = InFlightOpClaim::try_acquire(&state.system_op_in_flight) else {
        return operation_in_progress_response();
    };
    if let Err(error) = schedule_detached_command(&state, vec!["restart".to_owned()], claim).await {
        return preflight_failed_response(&format!("{error:#}"));
    }
    (
        StatusCode::ACCEPTED,
        Json(json!({
            "accepted": true,
            "status": "restarting",
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::update::Channel;
    use crate::tasks::domain::{
        now_ms, PrincipalKind, Task, TaskBinding, TaskId, TaskKind, TaskOrigin, TaskPrincipal,
        TaskState,
    };
    use crate::test_state_dir;
    use crate::test_support::{
        bearer_headers, required_test_state, sealed, test_device, test_peer_device, test_state,
        test_transport_key_for,
    };
    use axum::body::Body;
    use axum::http::Request;
    use base64::Engine as _;
    use futures::future::BoxFuture;
    use serde_json::Value;
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt as _;

    #[derive(Clone)]
    struct MockOps {
        preflight: UpdatePreflight,
        restart_error: Option<String>,
        spawned: Arc<Mutex<Vec<Vec<String>>>>,
    }

    impl MockOps {
        fn ready_update(version: &str, channel: Channel) -> Self {
            Self {
                preflight: UpdatePreflight {
                    current_version: "0.14.0".into(),
                    latest_version: Some(version.into()),
                    update_available: true,
                    channel,
                    running_channel: Channel::Stable,
                    can_self_update: true,
                    can_restart: true,
                    blocker_reason: None,
                    release_url: Some(format!(
                        "https://github.com/osuki-dev/muqun-gateway/releases/tag/v{version}"
                    )),
                    check_error: None,
                },
                restart_error: None,
                spawned: Arc::default(),
            }
        }
    }

    impl SystemOps for MockOps {
        fn preflight_update(
            &self,
            channel_override: Option<&str>,
        ) -> BoxFuture<'_, Result<UpdatePreflight, InvalidChannelError>> {
            let mut result = self.preflight.clone();
            let parsed = match channel_override {
                Some(raw) => Channel::parse(raw)
                    .map(Some)
                    .map_err(|err| InvalidChannelError(err.to_string())),
                None => Ok(None),
            };
            Box::pin(async move {
                if let Some(ch) = parsed? {
                    result.channel = ch;
                }
                Ok(result)
            })
        }

        fn preflight_restart(&self) -> anyhow::Result<()> {
            match &self.restart_error {
                Some(msg) => anyhow::bail!("{msg}"),
                None => Ok(()),
            }
        }

        fn spawn_action(&self, args: Vec<String>) -> anyhow::Result<()> {
            self.spawned.lock().unwrap().push(args);
            Ok(())
        }
    }

    async fn seed_task(state: &AppState, id: &str, task_state: TaskState) {
        let now = now_ms();
        let task = Task {
            id: TaskId(id.to_owned()),
            kind: TaskKind::Delegation,
            goal: "check system route".into(),
            cwd: None,
            binding: TaskBinding::None,
            state: task_state,
            summary: None,
            exit_code: None,
            created_by: TaskPrincipal {
                kind: PrincipalKind::Device,
                id: "dev-1".into(),
            },
            created_ms: now,
            updated_ms: now,
            seq: 1,
            parent: None,
            origin: TaskOrigin::Device,
            label: None,
            requester_name: None,
            session_title: None,
            mentions: Vec::new(),
            client_ref: None,
            requester_server_id: None,
            reopened_ms: None,
            reopen_count: 0,
        };
        state.tasks.insert_for_test(&task).await;
    }

    fn router(state: AppState) -> Router {
        mount(Router::new())
            .layer(axum::middleware::from_fn_with_state(
                state.clone(),
                super::super::server::encrypted_transport,
            ))
            .with_state(state)
    }

    async fn call(
        state: &AppState,
        method: &str,
        uri: &str,
        headers: Option<HeaderMap>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder().method(method).uri(uri);
        if let Some(headers) = headers {
            for (name, val) in headers {
                if let Some(name) = name {
                    req = req.header(name, val);
                }
            }
        }
        let body = match body {
            Some(v) => {
                req = req.header("content-type", "application/json");
                Body::from(v.to_string())
            }
            None => Body::empty(),
        };
        let resp = router(state.clone())
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn system_routes_enforce_owner_authentication() {
        let mut state = test_state(
            "admin",
            vec![
                test_device("app-1", "app-token"),
                test_peer_device("peer-1", "peer-token"),
            ],
        );
        state.system_ops = Some(Arc::new(MockOps::ready_update("0.14.1", Channel::Stable)));

        for (method, uri, body) in [
            ("GET", "/api/system/update", None),
            ("POST", "/api/system/update", Some(json!({}))),
            ("POST", "/api/system/restart", Some(json!({}))),
        ] {
            let (status, _) = call(&state, method, uri, None, body.clone()).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");

            let (status, answer) = call(
                &state,
                method,
                uri,
                Some(bearer_headers("wrong-token")),
                body.clone(),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}: {answer}");
            assert_eq!(answer["error"]["code"], "invalid_token");

            let (status, answer) = call(
                &state,
                method,
                uri,
                Some(bearer_headers("peer-token")),
                body.clone(),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}: {answer}");
            assert_eq!(answer["error"]["code"], "peer_forbidden");

            for caller_token in ["app-token", "admin"] {
                let (status, answer) = call(
                    &state,
                    method,
                    uri,
                    Some(bearer_headers(caller_token)),
                    body.clone(),
                )
                .await;
                assert!(
                    status == StatusCode::OK || status == StatusCode::ACCEPTED,
                    "{caller_token} {method} {uri} -> {status}: {answer}"
                );
            }
        }

        // In `required` transport mode: unsealed device gets 426, stripped cleartext proof gets 403,
        // and a sealed v2 envelope for `app-1` succeeds and decrypts cleanly.
        let mut required = required_test_state(
            "admin",
            vec![
                sealed(test_device("app-1", "app-token")),
                test_device("old-app", "old-token"),
            ],
        );
        required.system_ops = Some(Arc::new(MockOps::ready_update("0.14.1", Channel::Stable)));
        let (status, _) = call(
            &required,
            "GET",
            "/api/system/update",
            Some(bearer_headers("old-token")),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UPGRADE_REQUIRED);

        let material = crate::connectivity::transport::decode_key(&test_transport_key_for(
            &crate::hash_token("app-token"),
        ))
        .unwrap();
        let payload = json!({
            "token": "app-token",
            "content_type": null,
            "body": "",
        });
        let envelope = crate::connectivity::transport::seal_version(
            crate::connectivity::transport::VERSION_V2,
            &material,
            crate::connectivity::transport::Direction::Request,
            b"GET /api/system/update",
            &serde_json::to_vec(&payload).unwrap(),
            crate::now_unix_ms(),
        )
        .unwrap();
        let sealed_req = Request::builder()
            .method("GET")
            .uri("/api/system/update")
            .header(crate::TRANSPORT_HEADER, "1")
            .header(crate::TRANSPORT_DEVICE_HEADER, "app-1")
            .body(Body::from(serde_json::to_vec(&envelope).unwrap()))
            .unwrap();
        let resp = router(required).oneshot(sealed_req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let resp_bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let resp_env: crate::connectivity::transport::Envelope =
            serde_json::from_slice(&resp_bytes).unwrap();
        let aad = format!("GET /api/system/update\n{}", envelope.nonce);
        let opened = crate::connectivity::transport::open(
            &material,
            crate::connectivity::transport::Direction::Response,
            aad.as_bytes(),
            &resp_env,
            crate::now_unix_ms(),
        )
        .unwrap();
        let inner: Value = serde_json::from_slice(&opened).unwrap();
        assert_eq!(inner["status"], 200);
        let decoded_body: Value = serde_json::from_slice(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(inner["body"].as_str().unwrap())
                .unwrap(),
        )
        .unwrap();
        assert_eq!(decoded_body["current_version"], "0.14.0");
        assert_eq!(decoded_body["update_available"], true);
    }

    #[tokio::test]
    async fn get_system_update_reports_exact_shape_counts_and_invalid_channel() {
        let mut state = test_state("admin", vec![test_device("app-1", "app-token")]);
        let mut mock = MockOps::ready_update("0.14.1-preview.3", Channel::Preview);
        mock.preflight.can_self_update = false;
        mock.preflight.can_restart = true;
        mock.preflight.blocker_reason = Some("not a standalone user installation".into());
        mock.preflight.check_error = Some("offline".into());
        mock.preflight.latest_version = None;
        mock.preflight.update_available = false;
        mock.preflight.release_url = None;
        state.system_ops = Some(Arc::new(mock));

        // Seed 2 active tasks (Queued + Working), 1 terminal task (Done), and 1 active PTY slot.
        seed_task(&state, "t_queued", TaskState::Queued).await;
        seed_task(&state, "t_working", TaskState::Working).await;
        seed_task(&state, "t_done", TaskState::Done).await;
        let _pty_slot = state.pty_connections.admit("app-1").unwrap();

        let headers = crate::test_support::bearer_headers("app-token");
        let (status, body) = call(
            &state,
            "GET",
            "/api/system/update?channel=preview",
            Some(headers.clone()),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["current_version"], "0.14.0");
        assert_eq!(body["latest_version"], Value::Null);
        assert_eq!(body["update_available"], false);
        assert_eq!(body["channel"], "preview");
        assert_eq!(body["can_self_update"], false);
        assert_eq!(body["can_restart"], true);
        assert_eq!(body["blocker_reason"], "not a standalone user installation");
        assert_eq!(body["release_url"], Value::Null);
        assert_eq!(body["check_error"], "offline");
        assert_eq!(body["active_tasks"], 2);
        assert_eq!(body["active_pty_sessions"], 1);

        let (status, err) = call(
            &state,
            "GET",
            "/api/system/update?channel=canary",
            Some(headers),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{err}");
        assert_eq!(err["error"], "invalid_channel");
        assert!(err["message"].is_string());
    }

    #[tokio::test]
    async fn post_system_update_covers_validation_preflight_uptodate_busy_and_accept() {
        let mut state = test_state("admin", vec![test_device("app-1", "app-token")]);
        let headers = crate::test_support::bearer_headers("app-token");

        // 1. Real unmocked preflight in test environment fails cleanly without spawning/killing.
        let (status, body) = call(
            &state,
            "POST",
            "/api/system/update",
            Some(headers.clone()),
            Some(json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "preflight_failed");
        assert_eq!(body["can_confirm"], false);

        // 2. Invalid channel returns 400 with can_confirm: false.
        let mock = MockOps::ready_update("0.14.1", Channel::Stable);
        let spawned = mock.spawned.clone();
        state.system_ops = Some(Arc::new(mock));
        let (status, body) = call(
            &state,
            "POST",
            "/api/system/update",
            Some(headers.clone()),
            Some(json!({ "channel": "nightly;id" })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "invalid_channel");
        assert_eq!(body["can_confirm"], false);
        assert!(spawned.lock().unwrap().is_empty());

        // 3. Up to date on matching channel returns 200.
        let mut up_to_date = MockOps::ready_update("0.14.0", Channel::Stable);
        up_to_date.preflight.update_available = false;
        state.system_ops = Some(Arc::new(up_to_date));
        let (status, body) = call(
            &state,
            "POST",
            "/api/system/update",
            Some(headers.clone()),
            Some(json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body,
            json!({
                "accepted": false,
                "status": "up_to_date",
                "current_version": "0.14.0",
                "latest_version": "0.14.0",
                "channel": "stable",
            })
        );

        // 3b. Offline check error returns 409 preflight_failed.
        let mut offline = MockOps::ready_update("0.14.1", Channel::Stable);
        offline.preflight.latest_version = None;
        offline.preflight.update_available = false;
        offline.preflight.release_url = None;
        offline.preflight.check_error = Some("network unreachable".into());
        state.system_ops = Some(Arc::new(offline));
        let (status, body) = call(
            &state,
            "POST",
            "/api/system/update",
            Some(headers.clone()),
            Some(json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "preflight_failed");
        assert_eq!(body["can_confirm"], false);

        // 3c. Cross-channel downgrade refused when !update_available.
        let mut downgrade = MockOps::ready_update("0.14.0", Channel::Stable);
        downgrade.preflight.current_version = "0.14.1-preview.1".into();
        downgrade.preflight.running_channel = Channel::Preview;
        downgrade.preflight.update_available = false;
        state.system_ops = Some(Arc::new(downgrade));
        let (status, body) = call(
            &state,
            "POST",
            "/api/system/update",
            Some(headers.clone()),
            Some(json!({ "channel": "stable" })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "preflight_failed");
        assert_eq!(body["can_confirm"], false);

        // 3d. Idle daemon with available update succeeds without confirm_busy.
        let idle_ready = MockOps::ready_update("0.14.1", Channel::Stable);
        let idle_spawned = idle_ready.spawned.clone();
        state.system_ops = Some(Arc::new(idle_ready));
        let (status, body) = call(
            &state,
            "POST",
            "/api/system/update",
            Some(headers.clone()),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(body["status"], "updating");
        assert_eq!(
            *idle_spawned.lock().unwrap(),
            vec![vec![
                "update".to_owned(),
                "--channel".to_owned(),
                "stable".to_owned(),
            ]]
        );

        // 4. Busy without confirm_busy -> 409 busy with active counts and can_confirm: true.
        let mock = MockOps::ready_update("0.14.1-preview.4", Channel::Preview);
        let spawned = mock.spawned.clone();
        state.system_ops = Some(Arc::new(mock));
        seed_task(&state, "t_wait", TaskState::Waiting).await;
        let pty_slot = state.pty_connections.admit("app-1").unwrap();

        let (status, body) = call(
            &state,
            "POST",
            "/api/system/update",
            Some(headers.clone()),
            Some(json!({ "channel": "preview" })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "busy");
        assert_eq!(body["active_tasks"], 1);
        assert_eq!(body["active_pty_sessions"], 1);
        assert_eq!(body["can_confirm"], true);
        assert!(spawned.lock().unwrap().is_empty());

        // 5. Busy with confirm_busy: true -> 202 updating and exact verified CLI args.
        let (status, body) = call(
            &state,
            "POST",
            "/api/system/update",
            Some(headers),
            Some(json!({ "channel": "preview", "confirm_busy": true })),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(
            body,
            json!({
                "accepted": true,
                "status": "updating",
                "current_version": "0.14.0",
                "target_version": "0.14.1-preview.4",
                "channel": "preview",
            })
        );
        assert_eq!(
            *spawned.lock().unwrap(),
            vec![vec![
                "update".to_owned(),
                "--channel".to_owned(),
                "preview".to_owned(),
            ]]
        );
        drop(pty_slot);
    }

    #[tokio::test]
    async fn post_system_restart_covers_preflight_busy_and_accept() {
        let mut state = test_state("admin", vec![test_device("app-1", "app-token")]);
        let headers = crate::test_support::bearer_headers("app-token");

        // 1. Real unmocked preflight fails cleanly without killing the test runner.
        let (status, body) = call(
            &state,
            "POST",
            "/api/system/restart",
            Some(headers.clone()),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "preflight_failed");
        assert_eq!(body["can_confirm"], false);

        // 2. Explicit preflight blocker returns 409 preflight_failed.
        let mut blocked = MockOps::ready_update("0.14.1", Channel::Stable);
        blocked.restart_error = Some("gateway is managed by a system service".into());
        state.system_ops = Some(Arc::new(blocked));
        let (status, body) = call(
            &state,
            "POST",
            "/api/system/restart",
            Some(headers.clone()),
            Some(json!({ "confirm_busy": true })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "preflight_failed");
        assert_eq!(body["can_confirm"], false);
        assert!(body["message"].as_str().unwrap().contains("system service"));

        // 3. Busy without confirm_busy -> 409 busy; with confirm_busy -> 202 restarting.
        let mock = MockOps::ready_update("0.14.1", Channel::Stable);
        let spawned = mock.spawned.clone();
        state.system_ops = Some(Arc::new(mock));
        let pty_slot = state.pty_connections.admit("app-1").unwrap();

        let (status, body) = call(
            &state,
            "POST",
            "/api/system/restart",
            Some(headers.clone()),
            Some(json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "busy");
        assert_eq!(body["active_tasks"], 0);
        assert_eq!(body["active_pty_sessions"], 1);
        assert_eq!(body["can_confirm"], true);
        assert!(spawned.lock().unwrap().is_empty());

        let (status, body) = call(
            &state,
            "POST",
            "/api/system/restart",
            Some(headers),
            Some(json!({ "confirm_busy": true })),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(body, json!({ "accepted": true, "status": "restarting" }));
        assert_eq!(*spawned.lock().unwrap(), vec![vec!["restart".to_owned()]]);
        drop(pty_slot);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn detached_spawner_creates_0600_logs_runs_setsid_and_does_not_leak_state_lock() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = test_state_dir().join(format!("detached-spawn-{}", uuid::Uuid::new_v4()));
        let lock_dir = root.join("lock");
        let log_dir = root.join("logs");
        let log_path = log_dir.join("gateway.log");

        let lock = crate::platform::state_lock::StateLock::acquire(&lock_dir).unwrap();
        let log_file = super::super::store::open_private_append_log(&log_path).unwrap();
        assert_eq!(
            std::fs::metadata(&log_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&log_path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let prepared = PreparedCommand {
            exe: std::path::PathBuf::from("/bin/sh"),
            args: vec![
                "-c".to_owned(),
                "printf 'sid=%s pid=%s\n' \"$(ps -o sid= -p $$ | tr -d ' ')\" \"$$\"; sleep 0.2"
                    .to_owned(),
            ],
            log_file,
        };
        let mut child =
            spawn_prepared_command(prepared, &crate::platform::scope::Placement::Direct).unwrap();
        drop(lock);
        // StateLock must be immediately re-acquirable while the child is still sleeping
        // (proving CLOEXEC prevented fd leakage across exec).
        assert!(
            crate::platform::state_lock::acquire_within(&lock_dir, Duration::from_secs(2)).is_ok()
        );

        let status = child.wait().await.unwrap();
        assert!(status.success());
        let logged = std::fs::read_to_string(&log_path).unwrap();
        let parent_sid = unsafe { libc::getsid(0) };
        let child_sid: i32 = logged
            .split_whitespace()
            .find_map(|tok| tok.strip_prefix("sid="))
            .unwrap()
            .parse()
            .unwrap();
        let child_pid: i32 = logged
            .split_whitespace()
            .find_map(|tok| tok.strip_prefix("pid="))
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(
            child_sid, child_pid,
            "child must become its own session leader"
        );
        assert_ne!(child_sid, parent_sid, "child must leave parent session");

        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn concurrent_system_operation_returns_409_operation_in_progress() {
        let ops = MockOps::ready_update("9.9.9", Channel::Stable);
        let mut state = test_state("admin", vec![test_device("app-1", "app-token")]);
        state.system_ops = Some(Arc::new(ops));
        state.system_op_in_flight.store(true, Ordering::Release);
        let headers = bearer_headers("app-token");

        let (upd_status, upd_body) = call(
            &state,
            "POST",
            "/api/system/update",
            Some(headers.clone()),
            Some(json!({})),
        )
        .await;
        assert_eq!(upd_status, StatusCode::CONFLICT, "{upd_body}");
        assert_eq!(upd_body["error"], "operation_in_progress");
        assert_eq!(upd_body["can_confirm"], false);

        let (rst_status, rst_body) = call(
            &state,
            "POST",
            "/api/system/restart",
            Some(headers),
            Some(json!({})),
        )
        .await;
        assert_eq!(rst_status, StatusCode::CONFLICT, "{rst_body}");
        assert_eq!(rst_body["error"], "operation_in_progress");
        assert_eq!(rst_body["can_confirm"], false);
    }

    #[tokio::test]
    async fn patch_meta_updates_live_label_on_get_meta() {
        let state = test_state("admin", vec![test_device("app-1", "app-token")]);
        let cfg_path = super::super::store::config_dir()
            .unwrap()
            .join(crate::CONFIG_FILE);
        {
            let _lock = super::super::store::acquire_config_lock(&cfg_path).unwrap();
            if !cfg_path.exists() {
                super::super::store::write_config(&cfg_path, &state.config).unwrap();
            }
        }
        let headers = bearer_headers("app-token");
        let app = super::super::routes::mount(Router::new()).with_state(state.clone());

        let rename_req = Request::builder()
            .method("PATCH")
            .uri("/api/meta")
            .header("authorization", headers["authorization"].clone())
            .header("content-type", "application/json")
            .body(Body::from(r#"{"label":"Live Renamed Box"}"#))
            .unwrap();
        let rename_resp = app.clone().oneshot(rename_req).await.unwrap();
        assert_eq!(rename_resp.status(), StatusCode::OK);

        let meta_req = Request::builder()
            .method("GET")
            .uri("/api/meta")
            .header("authorization", headers["authorization"].clone())
            .body(Body::empty())
            .unwrap();
        let meta_resp = app.oneshot(meta_req).await.unwrap();
        assert_eq!(meta_resp.status(), StatusCode::OK);
        let meta_bytes = axum::body::to_bytes(meta_resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let meta_json: Value = serde_json::from_slice(&meta_bytes).unwrap();
        assert_eq!(meta_json["label"], "Live Renamed Box");
    }
}
