use std::sync::{Arc, Mutex};

use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
    Router,
};
use serde_json::{json, Value};
use tower::ServiceExt;

use super::{store, ReviewerSpec, Run, Start};
use crate::tasks::{
    domain::{
        PrincipalKind, Task, TaskBinding, TaskId, TaskKind, TaskOrigin, TaskPrincipal, TaskState,
    },
    ports::TaskStore,
    store_sqlite::SqliteTaskStore,
};
use crate::test_support::{FakeAgent, FakeMcp};
use crate::{test_device, test_state, AppState};

fn request() -> Start {
    Start {
        client_ref: "request-1".into(),
        goal: "Investigate terminal delay and verify the fix".into(),
        cwd: std::env::temp_dir().to_string_lossy().into_owned(),
        coordinator: "opencode".into(),
        model: None,
        variant: None,
        asid: None,
        attachments: vec![],
        mode: None,
        reviewer: None,
        max_review_rounds: None,
        computer_ids: vec![],
        mentions: vec![],
        machine: None,
        auto_approve: None,
        shepherd_pool: vec![],
        agent_pool: vec![],
        auto_failover: None,
        auto_review: None,
    }
}

fn state() -> AppState {
    test_state(
        "admin",
        vec![
            test_device("owner", "token"),
            test_device("other", "other-token"),
            crate::test_support::test_peer_device("peer", "peer-token"),
        ],
    )
}

async fn call(
    state: &AppState,
    token: &str,
    method: &str,
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = super::mount(Router::new())
        .with_state(state.clone())
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn concurrent_reservations_have_one_dispatch_owner_and_survive_reopen() {
    let path =
        crate::test_state_dir().join(format!("orchestration-{}.sqlite3", uuid::Uuid::new_v4()));
    let db = crate::platform::store::sqlite::SqliteStore::open(&path, None, &[store::MIGRATION])
        .unwrap();
    let (a, b) = tokio::join!(
        store::reserve(&db, "owner".into(), request()),
        store::reserve(&db, "owner".into(), request())
    );
    let (a, first) = a.unwrap();
    let (b, second) = b.unwrap();
    assert_eq!(a.id, b.id);
    assert_ne!(first, second);
    drop(db);
    let db = crate::platform::store::sqlite::SqliteStore::open(&path, None, &[store::MIGRATION])
        .unwrap();
    let (replayed, fresh) = store::reserve(&db, "owner".into(), request())
        .await
        .unwrap();
    assert!(!fresh);
    assert_eq!(replayed.id, a.id);
    assert!(store::by_ref(&db, "other".into(), request().client_ref)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn create_dispatches_once_and_conflicting_replay_never_sends() {
    let state = state();
    let mut agent = FakeAgent::new("opencode").with_sessions(&[("opencode_new", 1)]);
    agent.mcp = Some(Arc::new(Mutex::new(FakeMcp::default())));
    let prompts = agent.prompts.clone();
    state.agent_runtime.attach_for_test(agent.manager()).await;
    let body = json!(request());
    let (status, first) = call(&state, "token", "POST", "/api/orchestrations", body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert!(first["run"]["task_id"].is_string(), "{first}");
    assert_eq!(prompts.lock().unwrap().len(), 1);
    let (_, second) = call(&state, "token", "POST", "/api/orchestrations", body.clone()).await;
    assert_eq!(first["run"]["id"], second["run"]["id"]);
    let mut changed = body;
    changed["goal"] = json!("Do different work");
    assert_eq!(
        call(&state, "token", "POST", "/api/orchestrations", changed)
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(prompts.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn uncertain_dispatch_is_shared_with_paired_apps_and_refuses_unknown_tokens() {
    let state = state();
    let mut requested = request();
    requested.cwd = "/directory-no-longer-present".into();
    let (run, _) = store::reserve(&state.db, "owner".into(), requested.clone())
        .await
        .unwrap();
    let (status, replayed) = call(
        &state,
        "token",
        "POST",
        "/api/orchestrations",
        json!(requested),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(replayed["phase"], "dispatch_unconfirmed");
    let path = format!("/api/orchestrations/{}", run.id);
    assert_eq!(
        call(&state, "other-token", "GET", &path, Value::Null)
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        call(&state, "invalid", "GET", &path, Value::Null).await.0,
        StatusCode::FORBIDDEN
    );
    let (_, listed) = call(
        &state,
        "other-token",
        "GET",
        "/api/orchestrations",
        Value::Null,
    )
    .await;
    assert_eq!(listed["runs"].as_array().unwrap().len(), 1);
    for (method, path, body) in [
        ("GET", path.as_str(), Value::Null),
        ("POST", "/api/orchestrations", json!(request())),
    ] {
        assert_eq!(
            call(&state, "peer-token", method, path, body).await.0,
            StatusCode::FORBIDDEN
        );
    }
}

async fn insert_task(
    state: &AppState,
    reference: Option<String>,
    parent: Option<TaskId>,
    status: TaskState,
) -> Task {
    SqliteTaskStore::new(state.db.clone())
        .insert(&Task {
            id: TaskId::new(),
            kind: TaskKind::Delegation,
            goal: "bounded work".into(),
            cwd: None,
            binding: TaskBinding::None,
            state: status,
            summary: None,
            exit_code: None,
            created_by: TaskPrincipal {
                kind: PrincipalKind::Device,
                id: "owner".into(),
            },
            created_ms: 1,
            updated_ms: 1,
            seq: 0,
            parent,
            origin: TaskOrigin::Device,
            label: None,
            requester_name: None,
            session_title: None,
            mentions: vec![],
            client_ref: reference,
            requester_server_id: None,
            reopened_ms: None,
            reopen_count: 0,
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn recovers_lost_binding_and_never_calls_an_idle_coordinator_verified() {
    let state = state();
    let (run, _) = store::reserve(&state.db, "owner".into(), request())
        .await
        .unwrap();
    let task = insert_task(
        &state,
        Some(run.task_ref()),
        None,
        TaskState::IdleUnconfirmed,
    )
    .await;
    let path = format!("/api/orchestrations/{}", run.id);
    let (_, idle) = call(&state, "token", "GET", &path, Value::Null).await;
    assert_eq!(idle["run"]["task_id"], task.id.0);
    assert_eq!(idle["phase"], "awaiting_review");
    assert_eq!(idle["accepted"], false);
    insert_task(&state, None, Some(task.id), TaskState::Working).await;
    let (_, working) = call(&state, "token", "GET", &path, Value::Null).await;
    assert_eq!(working["phase"], "working");
    assert_eq!(working["tasks"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn unavailable_coordinator_is_rejected_before_reserving_work() {
    let state = state();
    let (status, _) = call(
        &state,
        "token",
        "POST",
        "/api/orchestrations",
        json!(request()),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(store::list(&state.db).await.unwrap().is_empty());
}

#[tokio::test]
async fn existing_composer_session_is_reused_and_busy_session_is_not_dispatched() {
    let state = state();
    let mut agent = FakeAgent::new("opencode").with_sessions(&[("existing", 1), ("busy", 2)]);
    agent.sessions[1].status = crate::agents::AgentSessionStatus::Busy;
    agent.mcp = Some(Arc::new(Mutex::new(FakeMcp::default())));
    let calls = agent.calls.clone();
    let prompts = agent.prompts.clone();
    state.agent_runtime.attach_for_test(agent.manager()).await;
    let mut body = json!(request());
    body["asid"] = json!("existing");
    let (status, result) = call(&state, "token", "POST", "/api/orchestrations", body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(result["tasks"][0]["binding"]["asid"], "existing");
    assert!(!calls.lock().unwrap().iter().any(|v| v == "create_session"));
    assert_eq!(prompts.lock().unwrap().len(), 1);
    body["client_ref"] = json!("busy-request");
    body["asid"] = json!("busy");
    let (status, _) = call(&state, "token", "POST", "/api/orchestrations", body).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(prompts.lock().unwrap().len(), 1);
    assert_eq!(store::list(&state.db).await.unwrap().len(), 1);
}

#[test]
fn reviewer_spec_included_in_prompt_and_round_bounds_validated() {
    let mut req = request();
    req.reviewer = Some(ReviewerSpec {
        agent: "claude".into(),
        model: Some("anthropic/opus-4.6".into()),
        variant: Some("high".into()),
        machine: Some("mac-studio".into()),
    });
    req.max_review_rounds = Some(3);
    let run = Run {
        id: "o_test".into(),
        owner: "owner".into(),
        request: req.clone(),
        created_ms: 1,
        task_id: None,
        state: super::RunState::for_request(&req),
    };
    let prompt = run.prompt();
    assert!(prompt.contains("claude"));
    assert!(prompt.contains("anthropic/opus-4.6"));
    assert!(prompt.contains("high"));
    assert!(prompt.contains("3 review round(s)"));
    let parsed: Start = serde_json::from_value(json!(req)).unwrap();
    assert_eq!(parsed, run.request);
}

#[tokio::test]
async fn mao_pipeline_exposes_universal_deliverables_gates_and_control_actions() {
    let state = state();
    let agent = FakeAgent::new("opencode").with_sessions(&[("coder-s", 1), ("rev-s", 2)]);
    state.agent_runtime.attach_for_test(agent.manager()).await;

    let mut req = request();
    req.asid = Some("coder-s".into());
    req.reviewer = Some(ReviewerSpec {
        agent: "opencode".into(),
        model: None,
        variant: None,
        machine: None,
    });
    req.max_review_rounds = Some(2);

    let (status, created) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let run_id = created["run"]["id"].as_str().unwrap().to_string();
    assert_eq!(created["mao_phase"], "coding");
    assert_eq!(created["coder"]["agent"], "opencode");
    assert_eq!(created["reviewer"]["agent"], "opencode");
    assert_eq!(created["quality_gates"].as_array().unwrap().len(), 4);

    let approve_path = format!("/api/orchestrations/{run_id}/approve");
    let rework_path = format!("/api/orchestrations/{run_id}/rework");
    let cancel_path = format!("/api/orchestrations/{run_id}/cancel");

    for forbidden_path in [&approve_path, &rework_path, &cancel_path] {
        let (status, _) = call(&state, "other-token", "POST", forbidden_path, Value::Null).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "non-owner must be forbidden on {forbidden_path}"
        );
    }

    let (status, approved) = call(&state, "token", "POST", &approve_path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(approved["accepted"], true);
    assert_eq!(approved["mao_phase"], "approved");
    assert_eq!(approved["phase"], "completed");

    let (status, cancelled) = call(&state, "token", "POST", &cancel_path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{cancelled}");
    assert_eq!(cancelled["accepted"], false);
    assert_eq!(cancelled["mao_phase"], "cancelled");
}

#[test]
fn parses_findings_and_strips_protocol_markers_from_summary() {
    let reply = "\
Missing null check before indexing sessions.
- MAO_ISSUE: [HIGH] src/routes.rs:42 | Guard empty session slice before unwrap
* MAO_ISSUE: [LOW] src/tests.rs:19 | Add boundary case
MAO_VERDICT: CHANGES_REQUESTED";

    let findings = super::parse_findings(reply);
    assert_eq!(findings.len(), 2);
    assert_eq!(findings[0].severity, "high");
    assert_eq!(findings[0].location, "src/routes.rs:42");
    assert_eq!(
        findings[0].message,
        "Guard empty session slice before unwrap"
    );
    assert_eq!(findings[1].severity, "low");
    assert_eq!(findings[1].location, "src/tests.rs:19");

    let (verdict, summary) = super::parse_verdict(reply);
    assert_eq!(verdict, "changes_requested");
    assert!(!summary.contains("MAO_VERDICT:"));
    assert!(!summary.contains("MAO_ISSUE:"));
    assert!(summary.contains("Missing null check"));
}

#[test]
fn low_severity_only_findings_auto_approve_in_gateway() {
    let reply = "\
Clean fix overall.\n\
- MAO_ISSUE: [LOW] src/routes.rs:12 | Consider renaming helper\n\
MAO_VERDICT: CHANGES_REQUESTED";

    let (verdict, summary) = super::parse_verdict(reply);
    assert_eq!(verdict, "approved");
    assert!(!summary.contains("MAO_VERDICT:"));
}

#[tokio::test]
async fn round_two_rework_tracks_new_rework_task_rather_than_settled_root() {
    let state = state();
    let mut req = request();
    req.reviewer = Some(ReviewerSpec {
        agent: "opencode".into(),
        model: None,
        variant: None,
        machine: None,
    });
    let (mut run, _) = store::reserve(&state.db, "owner".into(), req)
        .await
        .unwrap();
    let root = insert_task(&state, Some(run.task_ref()), None, TaskState::Done).await;
    let rework_task = insert_task(
        &state,
        Some(format!("{}:rework:2", run.task_ref())),
        Some(root.id.clone()),
        TaskState::Working,
    )
    .await;

    run.state.round = 2;
    run.state.reviewed_round = 1;
    run.state.steps.push(super::PipelineStep {
        kind: "rework".into(),
        round: 2,
        title: "Rework #2 · opencode".into(),
        detail: "Fix edge case".into(),
        status: "running".into(),
        asid: None,
        task_id: Some(rework_task.id.0.clone()),
        time_ms: 2,
    });
    store::save_state(&state.db, run.id.clone(), run.state.clone())
        .await
        .unwrap();

    let path = format!("/api/orchestrations/{}", run.id);
    let (status, fetched) = call(&state, "token", "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{fetched}");
    assert_eq!(fetched["round"], 2);
    assert_eq!(fetched["mao_phase"], "coding");
    assert!(fetched["reviewer"]["asid"].is_null());
}

#[test]
fn discovers_and_tracks_multiple_git_repositories_in_workspace() {
    let ws = crate::test_state_dir().join(format!("multi-repo-{}", uuid::Uuid::new_v4()));
    let repo_a = ws.join("gateway");
    let repo_b = ws.join("app");
    std::fs::create_dir_all(&repo_a).unwrap();
    std::fs::create_dir_all(&repo_b).unwrap();

    for (repo, file, content) in [
        (&repo_a, "api.rs", "pub fn v() -> u8 { 1 }\n"),
        (&repo_b, "client.ts", "export const v = 1;\n"),
    ] {
        for args in [
            vec!["init"],
            vec!["config", "user.name", "Test"],
            vec!["config", "user.email", "test@example.com"],
        ] {
            assert!(std::process::Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(&args)
                .status()
                .unwrap()
                .success());
        }
        std::fs::write(repo.join(file), content).unwrap();
        for args in [vec!["add", "."], vec!["commit", "-m", "init"]] {
            assert!(std::process::Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(&args)
                .status()
                .unwrap()
                .success());
        }
    }

    let base_commits = super::capture_base_commits(&ws.to_string_lossy(), "Sync gateway and app");
    assert_eq!(base_commits.len(), 2);

    // Modify repo_a in working tree and commit a change in repo_b mid-task.
    std::fs::write(repo_a.join("api.rs"), "pub fn v() -> u8 { 2 }\n").unwrap();
    std::fs::write(repo_b.join("client.ts"), "export const v = 2;\n").unwrap();
    assert!(std::process::Command::new("git")
        .arg("-C")
        .arg(&repo_b)
        .args(["commit", "-am", "bump v"])
        .status()
        .unwrap()
        .success());

    let (files, summary) = super::collect_local_repos_diff(
        &ws.to_string_lossy(),
        "Sync gateway and app",
        &base_commits,
        None,
    );
    let paths: Vec<_> = files.iter().map(|f| f.path.as_str()).collect();
    assert!(paths.contains(&"gateway/api.rs"), "{paths:?}");
    assert!(paths.contains(&"app/client.ts"), "{paths:?}");
    assert!(summary.contains("Repository: gateway"));
    assert!(summary.contains("Repository: app"));
    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn extract_timeline_evidence_captures_mcp_and_tool_file_changes() {
    use crate::agents::domain::{AgentPart, ToolCall, ToolCallStatus, ToolTime};

    let parts = [
        AgentPart::Tool(ToolCall {
            id: "tc-1".into(),
            name: "edit".into(),
            title: Some("Apply cross-repo patch".into()),
            input: json!({}),
            output: Some(json!("ok")),
            content: None,
            metadata: Some(json!({
                "files": [{
                    "path": "/remote/repo/app.ts",
                    "additions": 4,
                    "deletions": 1,
                    "diff": "+export const remoteReady = true;\n"
                }]
            })),
            state: ToolCallStatus::Completed,
            status: ToolCallStatus::Completed,
            error: None,
            child_session_id: None,
            background: false,
            input_partial: None,
            truncated: false,
            time: ToolTime::default(),
        }),
        AgentPart::Tool(ToolCall {
            id: "tc-2".into(),
            name: "muqun_tasks_delegate".into(),
            title: Some("Delegate remote mac test".into()),
            input: json!({"goal": "Run cargo test on mac-mini"}),
            output: Some(json!({"task_id": "t_remote_1", "state": "done"})),
            content: None,
            metadata: Some(json!({"exitCode": 0})),
            state: ToolCallStatus::Completed,
            status: ToolCallStatus::Completed,
            error: None,
            child_session_id: None,
            background: false,
            input_partial: None,
            truncated: false,
            time: ToolTime::default(),
        }),
        AgentPart::Diff {
            file: String::new(),
            diff: "+aggregated\n".into(),
        },
        AgentPart::Shell {
            shell_id: "sh-1".into(),
            command: "bun test".into(),
            status: "completed".into(),
            exit: Some(0.0),
            output: Some("2 pass".into()),
            truncated: false,
        },
    ];

    let (files, summary) = super::extract_timeline_evidence(parts.iter());
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, "/remote/repo/app.ts");
    assert_eq!(files[0].additions, 4);
    assert_eq!(files[0].deletions, 1);

    let mut merged = vec![super::ChangedFile {
        path: "repo/app.ts".into(),
        additions: 2,
        deletions: 1,
    }];
    super::merge_changed_files("/remote", &mut merged, files);
    super::merge_changed_files(
        "/remote",
        &mut merged,
        vec![
            super::ChangedFile {
                path: String::new(),
                additions: 99,
                deletions: 99,
            },
            super::ChangedFile {
                path: "/home/ryu/.gemini/antigravity-cli/brain/abc/scratch/e2e.py".into(),
                additions: 492,
                deletions: 20,
            },
            super::ChangedFile {
                path: "/tmp/throwaway.py".into(),
                additions: 10,
                deletions: 0,
            },
        ],
    );
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].path, "repo/app.ts");
    assert_eq!(merged[0].additions, 4);
    assert_eq!(merged[0].deletions, 1);

    let mut tmp_repo_files = Vec::new();
    super::merge_changed_files(
        "/tmp/isolated-worktree",
        &mut tmp_repo_files,
        vec![super::ChangedFile {
            path: "/tmp/isolated-worktree/src/main.rs".into(),
            additions: 12,
            deletions: 2,
        }],
    );
    assert_eq!(tmp_repo_files.len(), 1);
    assert_eq!(tmp_repo_files[0].path, "src/main.rs");
    assert!(summary.contains("Session Tool & MCP Execution Evidence"));
    assert!(summary.contains("muqun_tasks_delegate"));
    assert!(summary.contains("remoteReady"));
    assert!(summary.contains("bun test"));
}

#[tokio::test]
async fn remote_peer_child_task_prevents_skipping_review_when_local_git_empty() {
    let state = state();
    let agent = FakeAgent::new("opencode").with_sessions(&[("coder-s", 1), ("rev-s", 2)]);
    let prompts = agent.prompts.clone();
    state.agent_runtime.attach_for_test(agent.manager()).await;

    let ws = crate::test_state_dir().join(format!("non-git-remote-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&ws).unwrap();
    let mut req = request();
    req.cwd = ws.to_string_lossy().into_owned();
    req.asid = Some("coder-s".into());
    req.reviewer = Some(ReviewerSpec {
        agent: "opencode".into(),
        model: None,
        variant: None,
        machine: None,
    });
    let (status, created) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let run_id = created["run"]["id"].as_str().unwrap().to_string();
    let root_tid = created["tasks"][0]["task_id"].as_str().unwrap().to_string();

    // Mark coder done and insert a remote Peer child task delegated via Muqun MCP.
    let task_store = SqliteTaskStore::new(state.db.clone());
    task_store
        .insert(&Task {
            id: TaskId("t_peer_child".into()),
            kind: TaskKind::Delegation,
            goal: "Run verification on remote build Mac".into(),
            cwd: None,
            binding: TaskBinding::Peer {
                peer_id: "peer-1".into(),
                peer_server_id: "srv-mac".into(),
                remote_task_id: "t_remote_99".into(),
                peer_name: "Mac-Build".into(),
            },
            state: TaskState::Done,
            summary: Some("All remote tests passed on Mac-Build".into()),
            exit_code: Some(0),
            created_by: TaskPrincipal {
                kind: PrincipalKind::Device,
                id: "owner".into(),
            },
            created_ms: 10,
            updated_ms: 20,
            seq: 1,
            parent: Some(TaskId(root_tid.clone())),
            origin: TaskOrigin::Device,
            label: Some("remote-check".into()),
            requester_name: None,
            session_title: None,
            mentions: vec!["Mac-Build".into()],
            client_ref: None,
            requester_server_id: None,
            reopened_ms: None,
            reopen_count: 0,
        })
        .await
        .unwrap();
    task_store
        .transition(
            &TaskId(root_tid.clone()),
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::Done,
                source: "test".into(),
                note: None,
                summary: Some("Delegated work to Mac-Build via MCP".into()),
                exit_code: Some(0),
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();

    let path = format!("/api/orchestrations/{run_id}");
    let (status, fetched) = call(&state, "token", "GET", &path, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{fetched}");
    assert_eq!(fetched["mao_phase"], "reviewing");

    let captured_prompts = prompts.lock().unwrap();
    let review_prompt = captured_prompts
        .iter()
        .find(|p| p.contains("Read-Only Code Reviewer"))
        .expect("reviewer must be triggered even without local git diff");
    assert!(review_prompt.contains("Muqun MCP & Remote Computer Tasks"));
    assert!(review_prompt.contains("Mac-Build"));
    assert!(review_prompt.contains("All remote tests passed on Mac-Build"));
    drop(captured_prompts);
    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn preexisting_dirty_files_unchanged_during_turn_are_ignored_by_deliverables_gate() {
    let ws = crate::test_state_dir().join(format!("dirty-preturn-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&ws).unwrap();
    let run_git = |args: &[&str]| {
        let st = std::process::Command::new("git")
            .arg("-C")
            .arg(&ws)
            .args(args)
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?}");
    };
    run_git(&["init"]);
    run_git(&["config", "user.email", "t@example.com"]);
    run_git(&["config", "user.name", "T"]);
    std::fs::write(ws.join("app.rs"), "fn main() {}\n").unwrap();
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "init"]);

    // Pre-existing dirty working tree BEFORE the turn begins.
    std::fs::write(
        ws.join("app.rs"),
        "fn main() { println!(\"old dirty\"); }\n",
    )
    .unwrap();

    let cwd = ws.to_string_lossy().into_owned();
    let base_commits = super::capture_base_commits(&cwd, "Move cards to review");
    let base_fps = super::capture_worktree_fingerprints(&cwd, "Move cards to review");

    // Turn did NOT modify the repo -> pre-existing dirty file must NOT be misattributed!
    let (files, summary) = super::collect_local_repos_diff_since(
        &cwd,
        "Move cards to review",
        &base_commits,
        &base_fps,
        None,
    );
    assert!(
        files.is_empty(),
        "unchanged dirty repo should yield no diff: {files:?}"
    );
    assert!(summary.trim().is_empty());

    // Once the turn actually modifies a file in the dirty repo, deliverables ARE collected!
    std::fs::write(
        ws.join("app.rs"),
        "fn main() { println!(\"new edit in this turn\"); }\n",
    )
    .unwrap();
    let (files2, summary2) =
        super::collect_local_repos_diff_since(&cwd, "Fix main", &base_commits, &base_fps, None);
    assert_eq!(files2.len(), 1);
    assert!(summary2.contains("app.rs"));

    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn pre_dispatch_skips_quota_exhausted_coder_and_switches_to_configured_pool_agent() {
    use crate::agents::domain::account_limits::{AccountLimit, AccountLimitWindow, AccountLimits};

    let state = state();
    let mut claude = FakeAgent::new("claude").with_sessions(&[("claude_s1", 1)]);
    claude.account_limits = Some(AccountLimits {
        status: "available",
        reason: None,
        observed_at_ms: 1,
        ordinary_usage_allowed: Some(false),
        reset_credits: None,
        limits: vec![AccountLimit {
            id: "primary".into(),
            name: Some("5h window".into()),
            plan_type: None,
            model_id: None,
            credits: None,
            individual_limit: None,
            spend_control_reached: None,
            limit_reached_reason: Some("5-hour usage limit reached".into()),
            windows: vec![AccountLimitWindow {
                id: "5h".into(),
                label: Some("5h".into()),
                unit: "percent".into(),
                used: Some(100.0),
                limit: Some(100.0),
                remaining: Some(0.0),
                window_duration_minutes: Some(300),
                resets_at_ms: None,
            }],
        }],
    });
    let claude_prompts = claude.prompts.clone();

    let codex = FakeAgent::new("codex").with_sessions(&[("codex_s1", 1)]);
    let codex_prompts = codex.prompts.clone();

    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;

    let mut req = request();
    req.client_ref = "pre-failover-1".into();
    req.coordinator = "claude".into();
    req.reviewer = Some(ReviewerSpec {
        agent: "codex".into(),
        model: None,
        variant: None,
        machine: None,
    });
    req.auto_failover = Some(true);
    req.agent_pool = vec![
        ReviewerSpec {
            agent: "claude".into(),
            model: None,
            variant: None,
            machine: None,
        },
        ReviewerSpec {
            agent: "codex".into(),
            model: Some("gpt-5.6".into()),
            variant: None,
            machine: None,
        },
    ];

    let (status, body) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["coder"]["agent"], "codex");
    assert_eq!(body["coder"]["model"], "gpt-5.6");
    assert_eq!(body["failover_count"], 1);
    assert!(claude_prompts.lock().unwrap().is_empty());
    assert_eq!(codex_prompts.lock().unwrap().len(), 1);
    let steps = body["steps"].as_array().unwrap();
    assert!(steps.iter().any(|s| s["kind"] == "failover"));
}

#[tokio::test]
async fn runtime_coder_quota_failure_auto_switches_to_next_configured_agent() {
    let state = state();
    let claude = FakeAgent::new("claude").with_sessions(&[("claude_s1", 1)]);
    let codex = FakeAgent::new("codex").with_sessions(&[("codex_s1", 1)]);
    let codex_prompts = codex.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;

    let mut req = request();
    req.client_ref = "runtime-coder-fo-1".into();
    req.coordinator = "claude".into();
    req.reviewer = Some(ReviewerSpec {
        agent: "codex".into(),
        model: None,
        variant: None,
        machine: None,
    });
    req.auto_failover = Some(true);
    req.agent_pool = vec![
        ReviewerSpec {
            agent: "claude".into(),
            model: None,
            variant: None,
            machine: None,
        },
        ReviewerSpec {
            agent: "codex".into(),
            model: Some("gpt-5.6".into()),
            variant: None,
            machine: None,
        },
    ];

    let (status, started) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{started}");
    let run_id = started["run"]["id"].as_str().unwrap().to_string();
    let root_tid = started["run"]["task_id"].as_str().unwrap().to_string();

    // Simulate primary Coder failing due to rate limit / quota exhaustion.
    SqliteTaskStore::new(state.db.clone())
        .transition(
            &TaskId(root_tid),
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::Failed,
                source: "test".into(),
                note: Some("HTTP 429 rate limit exceeded: quota exhausted".into()),
                summary: Some(
                    "HTTP 429 rate limit exceeded: usage limit reached for claude".into(),
                ),
                exit_code: None,
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();

    let (status, fetched) = call(
        &state,
        "token",
        "GET",
        &format!("/api/orchestrations/{run_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{fetched}");
    assert_eq!(fetched["mao_phase"], "coding");
    assert_eq!(fetched["coder"]["agent"], "codex");
    assert_eq!(fetched["coder"]["model"], "gpt-5.6");
    assert_eq!(fetched["failover_count"], 1);
    assert_eq!(codex_prompts.lock().unwrap().len(), 1);
    assert!(fetched["steps"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["kind"] == "failover"));
}

#[tokio::test]
async fn runtime_reviewer_rate_limit_failure_auto_switches_to_next_configured_agent() {
    let ws = crate::test_state_dir().join(format!("rev-fo-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&ws).unwrap();
    let run_git = |args: &[&str]| {
        let st = std::process::Command::new("git")
            .arg("-C")
            .arg(&ws)
            .args(args)
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?}");
    };
    run_git(&["init"]);
    run_git(&["config", "user.email", "t@example.com"]);
    run_git(&["config", "user.name", "T"]);
    std::fs::write(ws.join("lib.rs"), "pub fn a() {}\n").unwrap();
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "init"]);

    let state = state();
    let claude = FakeAgent::new("claude").with_sessions(&[("claude_s1", 1)]);
    let codex = FakeAgent::new("codex").with_sessions(&[("codex_s1", 1)]);
    let antigravity = FakeAgent::new("antigravity").with_sessions(&[("ag_s1", 1)]);
    let ag_prompts = antigravity.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;
    state
        .agent_runtime
        .attach_for_test(antigravity.manager())
        .await;

    let mut req = request();
    req.client_ref = "runtime-rev-fo-1".into();
    req.cwd = ws.to_string_lossy().into_owned();
    req.coordinator = "claude".into();
    req.reviewer = Some(ReviewerSpec {
        agent: "codex".into(),
        model: None,
        variant: None,
        machine: None,
    });
    req.auto_failover = Some(true);
    req.agent_pool = vec![
        ReviewerSpec {
            agent: "codex".into(),
            model: None,
            variant: None,
            machine: None,
        },
        ReviewerSpec {
            agent: "antigravity".into(),
            model: Some("gemini-4-neon".into()),
            variant: None,
            machine: None,
        },
    ];

    let (status, started) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{started}");
    let run_id = started["run"]["id"].as_str().unwrap().to_string();
    let root_tid = started["run"]["task_id"].as_str().unwrap().to_string();

    // Coder edits file and finishes.
    std::fs::write(ws.join("lib.rs"), "pub fn a() -> i32 { 42 }\n").unwrap();
    let task_store = SqliteTaskStore::new(state.db.clone());
    task_store
        .transition(
            &TaskId(root_tid),
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::Done,
                source: "test".into(),
                note: None,
                summary: Some("Updated lib.rs".into()),
                exit_code: Some(0),
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();

    // First read dispatches Reviewer (codex).
    let (status, reviewing) = call(
        &state,
        "token",
        "GET",
        &format!("/api/orchestrations/{run_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reviewing}");
    assert_eq!(reviewing["mao_phase"], "reviewing");
    let rev_tid = reviewing["run"]["state"]["reviewer_task_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Simulate Reviewer failing due to quota exhaustion.
    task_store
        .transition(
            &TaskId(rev_tid),
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::Failed,
                source: "test".into(),
                note: Some("insufficient_quota: model credits exhausted".into()),
                summary: Some("insufficient_quota: model credits exhausted".into()),
                exit_code: None,
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();

    // Next read automatically switches Reviewer to antigravity!
    let (status, switched) = call(
        &state,
        "token",
        "GET",
        &format!("/api/orchestrations/{run_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{switched}");
    assert_eq!(switched["mao_phase"], "reviewing");
    assert_eq!(switched["reviewer"]["agent"], "antigravity");
    assert_eq!(switched["reviewer"]["model"], "gemini-4-neon");
    assert_eq!(switched["failover_count"], 1);
    assert_eq!(ag_prompts.lock().unwrap().len(), 1);
    assert!(switched["steps"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["kind"] == "failover"));

    let _ = std::fs::remove_dir_all(&ws);
}

#[test]
fn account_limits_with_no_extra_credits_but_open_rate_window_is_not_exhausted() {
    use crate::agents::domain::account_limits::{
        AccountLimit, AccountLimitWindow, AccountLimits, Credits,
    };

    let limits = AccountLimits {
        status: "available",
        reason: None,
        observed_at_ms: 1,
        ordinary_usage_allowed: Some(true),
        reset_credits: None,
        limits: vec![AccountLimit {
            id: "sub".into(),
            name: Some("Plus".into()),
            plan_type: Some("plus".into()),
            model_id: None,
            credits: Some(Credits {
                has_credits: Some(false),
                unlimited: Some(false),
                balance: Some("0".into()),
                currency: None,
            }),
            individual_limit: None,
            spend_control_reached: Some(false),
            limit_reached_reason: None,
            windows: vec![AccountLimitWindow {
                id: "5h".into(),
                label: Some("5h".into()),
                unit: "percent".into(),
                used: Some(25.0),
                limit: Some(100.0),
                remaining: Some(75.0),
                window_duration_minutes: Some(300),
                resets_at_ms: None,
            }],
        }],
    };
    assert!(
        super::is_account_limits_exhausted(&limits, None).is_none(),
        "has_credits=false must not mark an account with remaining rate windows as exhausted"
    );
}

#[test]
fn pi_multi_provider_exhaustion_scopes_per_target_provider_and_requires_all_when_unscoped() {
    use crate::agents::domain::account_limits::{
        AccountLimit, AccountLimitWindow, AccountLimits, Credits,
    };

    let mixed = AccountLimits {
        status: "available",
        reason: None,
        observed_at_ms: 1,
        ordinary_usage_allowed: Some(true),
        reset_credits: None,
        limits: vec![
            AccountLimit {
                id: "pi-deepseek-cny".into(),
                name: Some("DeepSeek (CNY)".into()),
                plan_type: None,
                model_id: None,
                credits: Some(Credits {
                    has_credits: Some(false),
                    unlimited: Some(false),
                    balance: Some("0.00".into()),
                    currency: Some("CNY".into()),
                }),
                individual_limit: None,
                spend_control_reached: None,
                limit_reached_reason: Some("insufficient_balance".into()),
                windows: Vec::new(),
            },
            AccountLimit {
                id: "pi-openai-codex".into(),
                name: Some("OpenAI Codex".into()),
                plan_type: Some("plus".into()),
                model_id: None,
                credits: None,
                individual_limit: None,
                spend_control_reached: None,
                limit_reached_reason: None,
                windows: vec![AccountLimitWindow {
                    id: "primary".into(),
                    label: None,
                    unit: "percent".into(),
                    used: Some(25.0),
                    limit: Some(100.0),
                    remaining: Some(75.0),
                    window_duration_minutes: Some(300),
                    resets_at_ms: None,
                }],
            },
        ],
    };

    assert!(
        super::is_account_limits_exhausted(&mixed, None).is_none(),
        "one exhausted Pi provider alongside a healthy provider must not mark Pi exhausted"
    );
    assert_eq!(
        super::is_account_limits_exhausted(&mixed, Some("deepseek/deepseek-chat")),
        Some(("insufficient_balance".into(), false))
    );
    assert!(super::is_account_limits_exhausted(&mixed, Some("openai-codex/gpt-5.4")).is_none());
    assert!(
        super::is_account_limits_exhausted(&mixed, Some("anthropic/claude-sonnet-4")).is_none()
    );

    let all_exhausted = AccountLimits {
        status: "available",
        reason: None,
        observed_at_ms: 1,
        ordinary_usage_allowed: Some(false),
        reset_credits: None,
        limits: vec![
            mixed.limits[0].clone(),
            AccountLimit {
                windows: vec![AccountLimitWindow {
                    id: "primary".into(),
                    label: None,
                    unit: "percent".into(),
                    used: Some(100.0),
                    limit: Some(100.0),
                    remaining: Some(0.0),
                    window_duration_minutes: Some(300),
                    resets_at_ms: None,
                }],
                ..mixed.limits[1].clone()
            },
        ],
    };
    assert_eq!(
        super::is_account_limits_exhausted(&all_exhausted, None),
        Some(("insufficient_balance".into(), true))
    );
}

#[tokio::test]
async fn pool_instruction_reaches_coder_on_turn_one_and_failover_skips_same_agent_default_and_persists_task_id(
) {
    let state = state();
    let claude = FakeAgent::new("claude").with_sessions(&[("claude_s1", 1)]);
    let claude_prompts = claude.prompts.clone();
    let codex = FakeAgent::new("codex").with_sessions(&[("codex_s1", 1)]);
    let codex_prompts = codex.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;

    let mut req = request();
    req.client_ref = "pool-turn1-1".into();
    req.coordinator = "claude".into();
    req.model = Some("anthropic/claude-opus-4-6".into());
    req.reviewer = Some(ReviewerSpec {
        agent: "codex".into(),
        model: None,
        variant: None,
        machine: None,
    });
    req.auto_failover = Some(true);
    // Pool includes a model-less `claude` entry BEFORE `codex`: exhausting `claude` with
    // an explicit model must NOT bounce back to `claude (model: None)`!
    req.agent_pool = vec![
        ReviewerSpec {
            agent: "claude".into(),
            model: None,
            variant: None,
            machine: None,
        },
        ReviewerSpec {
            agent: "codex".into(),
            model: None,
            variant: None,
            machine: None,
        },
    ];

    let (status, started) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{started}");
    // Turn 1 coder prompt received the compact Advisor-Coordinator instruction!
    {
        let turn1_prompts = claude_prompts.lock().unwrap();
        assert_eq!(turn1_prompts.len(), 1);
        assert!(
            turn1_prompts[0].contains("Shepherd Lead mode"),
            "expected turn 1 prompt to carry Shepherd Lead instruction: {}",
            turn1_prompts[0]
        );
    }

    // Persisted task_id is saved in SQLite right away.
    let run_id = started["run"]["id"].as_str().unwrap().to_string();
    let persisted = store::read(&state.db, run_id.clone())
        .await
        .unwrap()
        .unwrap();
    assert!(persisted.task_id.is_some());

    // Fail primary coder with quota error -> switches straight to codex (skipping claude default),
    // and completing codex with zero workspace changes does NOT misreport the `:failover:` task
    // as an MCP child task!
    let root_tid = persisted.task_id.unwrap();
    let task_store = SqliteTaskStore::new(state.db.clone());
    task_store
        .transition(
            &TaskId(root_tid),
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::Failed,
                source: "test".into(),
                note: None,
                summary: Some("HTTP 429 rate limit exceeded".into()),
                exit_code: None,
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();

    let (status, after_fo) = call(
        &state,
        "token",
        "GET",
        &format!("/api/orchestrations/{run_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{after_fo}");
    assert_eq!(after_fo["coder"]["agent"], "codex");
    assert_eq!(codex_prompts.lock().unwrap().len(), 1);
    let fo_tid = after_fo["steps"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|s| s["kind"] == "coding")
        .and_then(|s| s["task_id"].as_str())
        .unwrap()
        .to_string();

    // Mark fallback coder done with no git diff -> must skip review (failover child excluded).
    task_store
        .transition(
            &TaskId(fo_tid),
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::Done,
                source: "test".into(),
                note: None,
                summary: Some("Answered directly, no code changes".into()),
                exit_code: Some(0),
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();

    let (status, done) = call(
        &state,
        "token",
        "GET",
        &format!("/api/orchestrations/{run_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(
        done["mao_phase"], "approved",
        "internal failover child task must not force code review when no files changed: {done}"
    );
}

#[tokio::test]
async fn rework_and_second_round_review_reuse_agent_session_without_terminal_session_error() {
    let ws = crate::test_state_dir().join(format!("mao-r2-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&ws).unwrap();
    let run_git = |args: &[&str]| {
        let st = std::process::Command::new("git")
            .arg("-C")
            .arg(&ws)
            .args(args)
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?}");
    };
    run_git(&["init"]);
    run_git(&["config", "user.email", "t@example.com"]);
    run_git(&["config", "user.name", "T"]);
    std::fs::write(ws.join("main.rs"), "fn main() {}\n").unwrap();
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "init"]);

    let state = state();
    let claude = FakeAgent::new("claude").with_sessions(&[("claude_s1", 1), ("claude_new", 1)]);
    let codex = FakeAgent::new("codex").with_sessions(&[("codex_rev_1", 1), ("codex_new", 1)]);
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;

    let mut req = request();
    req.client_ref = "r2-reuse-1".into();
    req.cwd = ws.to_string_lossy().into_owned();
    req.coordinator = "claude".into();
    req.reviewer = Some(ReviewerSpec {
        agent: "codex".into(),
        model: None,
        variant: None,
        machine: None,
    });
    req.max_review_rounds = Some(2);

    let (status, started) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{started}");
    let run_id = started["run"]["id"].as_str().unwrap().to_string();
    let root_tid = started["run"]["task_id"].as_str().unwrap().to_string();
    let task_store = SqliteTaskStore::new(state.db.clone());

    // Round 1 edit -> review #1
    std::fs::write(ws.join("main.rs"), "fn main() { let x = 1; }\n").unwrap();
    task_store
        .transition(
            &TaskId(root_tid),
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::Done,
                source: "test".into(),
                note: None,
                summary: Some("Round 1 edit".into()),
                exit_code: Some(0),
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();

    let (_, r1) = call(
        &state,
        "token",
        "GET",
        &format!("/api/orchestrations/{run_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(r1["mao_phase"], "reviewing", "{r1}");
    let rev1_tid = r1["run"]["state"]["reviewer_task_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Reviewer #1 requests changes -> triggers Rework #2 in existing coder_asid (must NOT fail with TerminalUnknown!)
    task_store
        .transition(
            &TaskId(rev1_tid),
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::Done,
                source: "test".into(),
                note: None,
                summary: Some("Please print x.\nMAO_VERDICT: CHANGES_REQUESTED".into()),
                exit_code: Some(0),
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();

    let (_, rw2) = call(
        &state,
        "token",
        "GET",
        &format!("/api/orchestrations/{run_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(
        rw2["mao_phase"], "coding",
        "rework #2 must dispatch into existing coder session without TerminalUnknown: {rw2}"
    );
    let rw2_tid = rw2["steps"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|s| s["kind"] == "rework")
        .and_then(|s| s["task_id"].as_str())
        .expect("rework #2 task_id")
        .to_string();

    // Round 2 edit -> Review #2 in existing reviewer_asid (must NOT fail with TerminalUnknown!)
    std::fs::write(ws.join("main.rs"), "fn main() { println!(\"1\"); }\n").unwrap();
    task_store
        .transition(
            &TaskId(rw2_tid),
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::Done,
                source: "test".into(),
                note: None,
                summary: Some("Printed 1".into()),
                exit_code: Some(0),
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();

    let (_, r2) = call(
        &state,
        "token",
        "GET",
        &format!("/api/orchestrations/{run_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(
        r2["mao_phase"], "reviewing",
        "review #2 must dispatch cleanly without TerminalUnknown: {r2}"
    );
    let _ = std::fs::remove_dir_all(&ws);
}

#[tokio::test]
async fn signal_cascade_preserves_warm_sticky_parent_and_fast_paths_lightweight_qa() {
    let state = state();
    let now = crate::tasks::domain::now_ms();
    let claude = FakeAgent::new("claude").with_sessions(&[("sticky_s1", now)]);
    let cursor = FakeAgent::new("cursor").with_sessions(&[("cursor_rev", now)]);
    let cursor_prompts = cursor.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(cursor.manager()).await;

    let mut req = request();
    req.client_ref = "sticky-qa-1".into();
    req.goal = "为什么这里重启后会重置？".into();
    req.coordinator = "claude".into();
    req.asid = Some("sticky_s1".into());
    req.reviewer = Some(ReviewerSpec {
        agent: "cursor".into(),
        model: None,
        variant: None,
        machine: None,
    });

    let (status, started) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{started}");
    assert_eq!(started["route_decision"]["cache_warm"], true);
    assert_eq!(started["route_decision"]["action"], "direct_fast");
    assert_eq!(started["skip_review"], true);
    assert_eq!(started["coder"]["agent"], "claude");
    assert_eq!(started["coder"]["asid"], "sticky_s1");

    // Coder completes without editing any files -> fast path accepts directly (0 reviewer calls!)
    let run_id = started["run"]["id"].as_str().unwrap().to_string();
    let root_tid = started["run"]["task_id"].as_str().unwrap().to_string();
    SqliteTaskStore::new(state.db.clone())
        .transition(
            &TaskId(root_tid),
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::Done,
                source: "test".into(),
                note: None,
                summary: Some("Explained root cause cleanly.".into()),
                exit_code: Some(0),
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();

    let (status, done) = call(
        &state,
        "token",
        "GET",
        &format!("/api/orchestrations/{run_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["mao_phase"], "approved");
    assert_eq!(done["accepted"], true);
    assert!(
        cursor_prompts.lock().unwrap().is_empty(),
        "lightweight Q&A fast path must not spin up a cold reviewer session"
    );
}

#[tokio::test]
async fn on_demand_advisor_consults_different_healthy_agent_without_touching_sticky_parent() {
    let state = state();
    let now = crate::tasks::domain::now_ms();
    let claude = FakeAgent::new("claude").with_sessions(&[("sticky_main", now)]);
    let cursor = FakeAgent::new("cursor").with_sessions(&[("cursor_adv", now)]);
    let cursor_prompts = cursor.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(cursor.manager()).await;

    let mut req = request();
    req.client_ref = "advisor-1".into();
    req.goal = "Refactor the authentication middleware safely".into();
    req.coordinator = "claude".into();
    req.asid = Some("sticky_main".into());
    req.reviewer = Some(ReviewerSpec {
        agent: "cursor".into(),
        model: None,
        variant: None,
        machine: None,
    });

    let (status, started) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{started}");
    let run_id = started["run"]["id"].as_str().unwrap().to_string();

    // Consult on-demand Advisor -> automatically picks different healthy agent (`cursor`)
    let (status, advising) = call(
        &state,
        "token",
        "POST",
        &format!("/api/orchestrations/{run_id}/advisor"),
        json!({ "question": "Check whether middleware token rotation has a race condition" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{advising}");
    assert_eq!(advising["advisor"]["agent"], "cursor");
    assert_eq!(advising["advisor"]["running"], true);
    assert_eq!(advising["coder"]["asid"], "sticky_main");
    let adv_tid = advising["advisor"]["task_id"]
        .as_str()
        .expect("advisor task_id")
        .to_string();
    assert_eq!(cursor_prompts.lock().unwrap().len(), 1);
    assert!(cursor_prompts.lock().unwrap()[0].contains("Read-Only Senior Technical Advisor"));

    // Advisor finishes -> summary recorded and advisor step completes
    SqliteTaskStore::new(state.db.clone())
        .transition(
            &TaskId(adv_tid),
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::Done,
                source: "test".into(),
                note: None,
                summary: Some("- Guard token refresh with a single-flight mutex.".into()),
                exit_code: Some(0),
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();

    let (status, updated) = call(
        &state,
        "token",
        "GET",
        &format!("/api/orchestrations/{run_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["advisor"]["running"], false);
    assert!(updated["advisor"]["summary"]
        .as_str()
        .unwrap_or_default()
        .contains("single-flight mutex"));
    assert!(updated["steps"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["kind"] == "advisor" && s["status"] == "completed"));
}

#[tokio::test]
async fn model_led_orchestration_completes_without_forcing_cold_reviewer() {
    let state = state();
    let now = crate::tasks::domain::now_ms();
    let claude = FakeAgent::new("claude").with_sessions(&[("lead_main", now)]);
    let codex = FakeAgent::new("codex").with_sessions(&[("codex_rev", now)]);
    let codex_prompts = codex.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;

    let mut req = request();
    req.client_ref = "model-led-1".into();
    req.goal = "Implement batch wait support cleanly".into();
    req.coordinator = "claude".into();
    req.asid = Some("lead_main".into());
    req.reviewer = Some(ReviewerSpec {
        agent: "codex".into(),
        model: None,
        variant: None,
        machine: None,
    });
    req.auto_review = Some(false);

    let (status, started) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{started}");
    assert_eq!(started["auto_review"], false);
    let run_id = started["run"]["id"].as_str().unwrap().to_string();
    let root_tid = started["run"]["task_id"].as_str().unwrap().to_string();

    // Mark the Lead Model task Done.
    SqliteTaskStore::new(state.db.clone())
        .transition(
            &TaskId(root_tid),
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::Done,
                source: "test".into(),
                note: None,
                summary: Some("Implemented batch wait and verified tests.".into()),
                exit_code: Some(0),
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();

    let (status, finished) = call(
        &state,
        "token",
        "GET",
        &format!("/api/orchestrations/{run_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{finished}");
    assert_eq!(finished["mao_phase"], "approved");
    assert_eq!(finished["accepted"], true);
    assert_eq!(finished["deliverables"]["verdict"], "model_led");
    assert!(
        codex_prompts.lock().unwrap().is_empty(),
        "Gateway must NOT spawn a cold Reviewer when auto_review is false"
    );
}

#[test]
fn antigravity_model_group_buckets_scope_exhaustion_per_family() {
    use crate::agents::domain::account_limits::{AccountLimit, AccountLimitWindow, AccountLimits};

    let limits = AccountLimits {
        status: "available",
        reason: None,
        observed_at_ms: 1,
        ordinary_usage_allowed: Some(true),
        reset_credits: None,
        limits: vec![
            AccountLimit {
                id: "antigravity-gemini".into(),
                name: Some("Gemini Models".into()),
                plan_type: Some("Google AI Ultra".into()),
                model_id: None,
                credits: None,
                individual_limit: None,
                spend_control_reached: None,
                limit_reached_reason: None,
                windows: vec![AccountLimitWindow {
                    id: "gemini-5h".into(),
                    label: None,
                    unit: "percent".into(),
                    used: Some(20.0),
                    limit: Some(100.0),
                    remaining: Some(80.0),
                    window_duration_minutes: Some(300),
                    resets_at_ms: None,
                }],
            },
            AccountLimit {
                id: "antigravity-3p".into(),
                name: Some("Claude and GPT models".into()),
                plan_type: None,
                model_id: None,
                credits: None,
                individual_limit: None,
                spend_control_reached: None,
                limit_reached_reason: Some("quota_exhausted".into()),
                windows: vec![AccountLimitWindow {
                    id: "3p-5h".into(),
                    label: None,
                    unit: "percent".into(),
                    used: Some(100.0),
                    limit: Some(100.0),
                    remaining: Some(0.0),
                    window_duration_minutes: Some(300),
                    resets_at_ms: None,
                }],
            },
        ],
    };

    // Exhausted 3P (Claude/GPT) group must not block Gemini models or whole-agent selection.
    assert!(super::is_account_limits_exhausted(&limits, None).is_none());
    assert!(super::is_account_limits_exhausted(&limits, Some("gemini-4-hydrogen")).is_none());
    let claude_hit = super::is_account_limits_exhausted(&limits, Some("claude-sonnet-5-5"))
        .expect("exhausted 3p group should report model-scoped exhaustion");
    assert!(!claude_hit.1, "single-group hit must not be agent-wide");
}

#[tokio::test]
async fn zero_config_auto_failover_switches_exhausted_coder_to_connected_healthy_agent() {
    let state = state();
    let claude = FakeAgent::new("claude").with_sessions(&[("claude_s1", 1)]);
    let codex = FakeAgent::new("codex").with_sessions(&[("codex_s1", 1)]);
    let codex_prompts = codex.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;

    let mut req = request();
    req.client_ref = "zero-cfg-fo-1".into();
    req.coordinator = "claude".into();
    req.auto_review = Some(false);
    req.auto_failover = Some(true);
    req.agent_pool = Vec::new(); // Empty pool: should auto-discover connected healthy agents!

    let (status, started) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{started}");
    let run_id = started["run"]["id"].as_str().unwrap().to_string();
    let root_tid = started["run"]["task_id"].as_str().unwrap().to_string();

    SqliteTaskStore::new(state.db.clone())
        .transition(
            &TaskId(root_tid),
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::Failed,
                source: "test".into(),
                note: Some("HTTP 429 rate_limit_error: quota exhausted".into()),
                summary: Some("HTTP 429 rate_limit_error: quota exhausted".into()),
                exit_code: None,
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();

    let (status, after_fo) = call(
        &state,
        "token",
        "GET",
        &format!("/api/orchestrations/{run_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{after_fo}");
    assert_eq!(after_fo["coder"]["agent"], "codex");
    assert_eq!(after_fo["failover_count"], 1);
    assert_eq!(after_fo["mao_phase"], "coding");
    let prompts = codex_prompts.lock().unwrap();
    assert_eq!(prompts.len(), 1);
    assert!(
        prompts[0].contains("git status"),
        "failover handoff should tell fallback coder to inspect existing workspace diff: {}",
        prompts[0]
    );
}

#[tokio::test]
async fn active_child_subtask_prevents_premature_coder_settlement() {
    let state = state();
    let now = crate::tasks::domain::now_ms();
    let claude = FakeAgent::new("claude").with_sessions(&[("lead_s1", now)]);
    state.agent_runtime.attach_for_test(claude.manager()).await;

    let mut req = request();
    req.client_ref = "barrier-subtask-1".into();
    req.coordinator = "claude".into();
    req.asid = Some("lead_s1".into());
    req.auto_review = Some(false);

    let (status, started) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{started}");
    let run_id = started["run"]["id"].as_str().unwrap().to_string();
    let root_tid = started["run"]["task_id"].as_str().unwrap().to_string();

    // Insert an active child sub-task (e.g. delegated to a remote machine or subagent).
    let child_id = TaskId("t_child_remote_work_0001".into());
    let task_store = SqliteTaskStore::new(state.db.clone());
    task_store
        .insert(&crate::tasks::domain::Task {
            id: child_id.clone(),
            kind: crate::tasks::domain::TaskKind::Delegation,
            goal: "Run remote build on mini".into(),
            cwd: None,
            binding: crate::tasks::domain::TaskBinding::Peer {
                peer_id: "p_mini".into(),
                peer_server_id: "srv_mini".into(),
                remote_task_id: "t_remote_1".into(),
                peer_name: "mini".into(),
            },
            state: TaskState::Working,
            summary: None,
            exit_code: None,
            created_by: crate::tasks::domain::TaskPrincipal {
                kind: crate::tasks::domain::PrincipalKind::Device,
                id: "dev_test".into(),
            },
            created_ms: now,
            updated_ms: now,
            seq: 0,
            parent: Some(TaskId(root_tid.clone())),
            origin: crate::tasks::domain::TaskOrigin::Agent,
            label: Some("mini build".into()),
            requester_name: None,
            session_title: None,
            mentions: Vec::new(),
            client_ref: Some("subtask-mini-1".into()),
            requester_server_id: None,
            reopened_ms: None,
            reopen_count: 0,
        })
        .await
        .unwrap();

    // Parent session pauses (`IdleUnconfirmed`) waiting for child notice.
    task_store
        .transition(
            &TaskId(root_tid.clone()),
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::IdleUnconfirmed,
                source: "test".into(),
                note: None,
                summary: Some("Waiting for mini build...".into()),
                exit_code: None,
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();

    let (status, mid) = call(
        &state,
        "token",
        "GET",
        &format!("/api/orchestrations/{run_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{mid}");
    assert_eq!(
        mid["mao_phase"], "coding",
        "must remain coding while child task on mini is still Working"
    );
    assert_eq!(mid["accepted"], false);

    // Once the child task finishes, reconciliation settles cleanly.
    task_store
        .transition(
            &child_id,
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::Done,
                source: "test".into(),
                note: None,
                summary: Some("Remote build passed on mini".into()),
                exit_code: Some(0),
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();

    let (status, done) = call(
        &state,
        "token",
        "GET",
        &format!("/api/orchestrations/{run_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["mao_phase"], "approved");
    assert_eq!(done["accepted"], true);
}

#[tokio::test]
async fn on_demand_audit_reviews_existing_session_and_pauses_findings_for_user_rework() {
    let state = state();
    let now = crate::tasks::domain::now_ms();
    let repo_dir = crate::state_dir()
        .unwrap()
        .join(format!("audit-repo-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&repo_dir).unwrap();
    let run_git = |args: &[&str]| {
        assert!(std::process::Command::new("git")
            .arg("-C")
            .arg(&repo_dir)
            .args(args)
            .status()
            .unwrap()
            .success());
    };
    run_git(&["init"]);
    run_git(&["config", "user.email", "dev@example.com"]);
    run_git(&["config", "user.name", "Dev"]);
    std::fs::write(repo_dir.join("service.rs"), "pub fn calc() -> i32 { 1 }\n").unwrap();
    run_git(&["add", "service.rs"]);
    run_git(&["commit", "-m", "init"]);
    // Simulate uncommitted coding changes made earlier in an ordinary session!
    std::fs::write(
        repo_dir.join("service.rs"),
        "pub fn calc() -> i32 { 1 / 0 }\n",
    )
    .unwrap();

    let claude = FakeAgent::new("claude").with_sessions(&[("coder_warm", now)]);
    let codex = FakeAgent::new("codex").with_sessions(&[("auditor_s1", now)]);
    let claude_prompts = claude.prompts.clone();
    let codex_prompts = codex.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;

    let (status, audited) = call(
        &state,
        "token",
        "POST",
        "/api/orchestrations/audit",
        json!({
            "client_ref": "audit-now-1",
            "cwd": repo_dir.display().to_string(),
            "coordinator": "claude",
            "asid": "coder_warm",
            "reviewer": {
                "agent": "codex",
                "model": "gpt-5-codex",
                "variant": "high"
            },
            "scope": "working",
            "focus": "Check arithmetic safety"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{audited}");
    assert_eq!(audited["mao_phase"], "reviewing");
    assert_eq!(audited["coder"]["asid"], "coder_warm");
    assert!(
        claude_prompts.lock().unwrap().is_empty(),
        "Audit must NOT send a coding prompt to the warm coder session"
    );
    {
        let rev_prompts = codex_prompts.lock().unwrap();
        assert_eq!(rev_prompts.len(), 1);
        assert!(
            rev_prompts[0].contains("1 / 0"),
            "Auditor must receive the existing uncommitted workspace diff: {}",
            rev_prompts[0]
        );
        assert!(rev_prompts[0].contains("Check arithmetic safety"));
    }

    let run_id = audited["run"]["id"].as_str().unwrap().to_string();
    let rev_tid = audited["run"]["state"]["reviewer_task_id"]
        .as_str()
        .unwrap()
        .to_string();
    SqliteTaskStore::new(state.db.clone())
        .transition(
            &TaskId(rev_tid),
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::Done,
                source: "test".into(),
                note: None,
                summary: Some(
                    "Division by zero found.\nMAO_ISSUE: [HIGH] service.rs:1 | Guard against zero divisor\nMAO_VERDICT: CHANGES_REQUESTED"
                        .into(),
                ),
                exit_code: Some(0),
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();

    let (status, paused) = call(
        &state,
        "token",
        "GET",
        &format!("/api/orchestrations/{run_id}"),
        Value::Null,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{paused}");
    assert_eq!(
        paused["mao_phase"], "changes_requested",
        "On-demand audit must pause with structured findings for developer review instead of editing silently"
    );
    assert_eq!(
        paused["deliverables"]["findings"].as_array().unwrap().len(),
        1
    );
    assert!(claude_prompts.lock().unwrap().is_empty());

    // Developer clicks "Fix selected" -> dispatches rework straight into `coder_warm`!
    let (status, reworked) = call(
        &state,
        "token",
        "POST",
        &format!("/api/orchestrations/{run_id}/rework"),
        json!({ "selected_findings": [0] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reworked}");
    assert_eq!(reworked["mao_phase"], "coding");
    assert_eq!(claude_prompts.lock().unwrap().len(), 1);
    assert!(claude_prompts.lock().unwrap()[0].contains("service.rs:1"));
}

#[tokio::test]
async fn dual_tier_shepherd_pool_rotates_within_strong_tier_and_injects_worker_quota_briefing() {
    use crate::agents::domain::account_limits::{AccountLimit, AccountLimitWindow, AccountLimits};

    let state = state();
    let mut claude = FakeAgent::new("claude").with_sessions(&[("claude_lead", 1)]);
    claude.account_limits = Some(AccountLimits {
        status: "available",
        reason: None,
        observed_at_ms: 1,
        ordinary_usage_allowed: Some(false),
        reset_credits: None,
        limits: vec![AccountLimit {
            id: "weekly".into(),
            name: Some("7-day".into()),
            plan_type: None,
            model_id: None,
            credits: None,
            individual_limit: None,
            spend_control_reached: None,
            limit_reached_reason: Some("quota_exhausted".into()),
            windows: vec![AccountLimitWindow {
                id: "7d".into(),
                label: None,
                unit: "percent".into(),
                used: Some(100.0),
                limit: Some(100.0),
                remaining: Some(0.0),
                window_duration_minutes: Some(10_080),
                resets_at_ms: None,
            }],
        }],
    });
    let mut codex = FakeAgent::new("codex").with_sessions(&[("codex_lead", 1)]);
    codex.account_limits = Some(AccountLimits {
        status: "available",
        reason: None,
        observed_at_ms: 1,
        ordinary_usage_allowed: Some(true),
        reset_credits: None,
        limits: vec![AccountLimit {
            id: "5h".into(),
            name: None,
            plan_type: None,
            model_id: None,
            credits: None,
            individual_limit: None,
            spend_control_reached: None,
            limit_reached_reason: None,
            windows: vec![AccountLimitWindow {
                id: "5h".into(),
                label: None,
                unit: "percent".into(),
                used: Some(25.0),
                limit: Some(100.0),
                remaining: Some(75.0),
                window_duration_minutes: Some(300),
                resets_at_ms: None,
            }],
        }],
    });
    let mut opencode = FakeAgent::new("opencode").with_sessions(&[("worker_fast", 1)]);
    opencode.account_limits = Some(AccountLimits {
        status: "available",
        reason: None,
        observed_at_ms: 1,
        ordinary_usage_allowed: Some(true),
        reset_credits: None,
        limits: vec![AccountLimit {
            id: "monthly".into(),
            name: None,
            plan_type: None,
            model_id: None,
            credits: None,
            individual_limit: None,
            spend_control_reached: None,
            limit_reached_reason: None,
            windows: vec![AccountLimitWindow {
                id: "m".into(),
                label: None,
                unit: "percent".into(),
                used: Some(15.0),
                limit: Some(100.0),
                remaining: Some(85.0),
                window_duration_minutes: Some(43_200),
                resets_at_ms: None,
            }],
        }],
    });

    let codex_prompts = codex.prompts.clone();
    let opencode_prompts = opencode.prompts.clone();
    state.agent_runtime.attach_for_test(claude.manager()).await;
    state.agent_runtime.attach_for_test(codex.manager()).await;
    state
        .agent_runtime
        .attach_for_test(opencode.manager())
        .await;

    let mut req = request();
    req.client_ref = "shepherd-dual-pool-1".into();
    req.goal = "Implement feature X and verify tests".into();
    req.coordinator = "claude".into();
    req.auto_review = Some(false);
    req.shepherd_pool = vec![
        ReviewerSpec {
            agent: "claude".into(),
            model: Some("claude-opus-4-7".into()),
            variant: None,
            machine: None,
        },
        ReviewerSpec {
            agent: "codex".into(),
            model: Some("openai/gpt-6.2-astra".into()),
            variant: Some("high".into()),
            machine: None,
        },
    ];
    req.agent_pool = vec![ReviewerSpec {
        agent: "opencode".into(),
        model: Some("deepseek/deepseek-flash".into()),
        variant: None,
        machine: None,
    }];

    let (status, started) = call(&state, "token", "POST", "/api/orchestrations", json!(req)).await;
    assert_eq!(status, StatusCode::OK, "{started}");
    // Exhausted claude must rotate ONLY within shepherd_pool -> codex (NOT opencode worker!)
    assert_eq!(started["coder"]["agent"], "codex");
    assert_eq!(started["coder"]["model"], "openai/gpt-6.2-astra");
    assert_eq!(started["failover_count"], 1);
    assert!(
        opencode_prompts.lock().unwrap().is_empty(),
        "fast worker pool must not be promoted to Shepherd Lead"
    );
    let sent = codex_prompts.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0].contains("Shepherd Lead mode")
            && sent[0].contains("opencode (deepseek/deepseek-flash) [85%]")
            && sent[0].contains("tasks.send"),
        "Shepherd Lead Turn 1 must receive live Worker Pool quota % and tasks.send guidance: {}",
        sent[0]
    );
}

#[tokio::test]
async fn tasks_send_steers_active_worker_and_resumes_settled_warm_worker_session() {
    let state = state();
    let now = crate::tasks::domain::now_ms();
    let mut worker = FakeAgent::new("codex").with_sessions(&[("worker_warm_s1", now)]);
    worker.sessions[0].status = crate::agents::AgentSessionStatus::Busy;
    let prompts = worker.prompts.clone();
    let deliveries = worker.deliveries.clone();
    state.agent_runtime.attach_for_test(worker.manager()).await;

    let by = TaskPrincipal {
        kind: PrincipalKind::Device,
        id: "owner".into(),
    };
    let tid = TaskId("t_worker_comm_00001".into());
    let task_store = SqliteTaskStore::new(state.db.clone());
    task_store
        .insert(&Task {
            id: tid.clone(),
            kind: TaskKind::Delegation,
            goal: "Build initial parser module".into(),
            cwd: Some(std::env::temp_dir().to_string_lossy().into_owned()),
            binding: TaskBinding::AgentSession {
                agent_id: "codex".into(),
                asid: "worker_warm_s1".into(),
            },
            state: TaskState::Working,
            summary: None,
            exit_code: None,
            created_by: by.clone(),
            created_ms: now,
            updated_ms: now,
            seq: 0,
            parent: None,
            origin: TaskOrigin::Agent,
            label: Some("worker".into()),
            requester_name: None,
            session_title: Some("Parser worker".into()),
            mentions: vec![],
            client_ref: None,
            requester_server_id: None,
            reopened_ms: None,
            reopen_count: 0,
        })
        .await
        .unwrap();

    // 1. Mid-turn steering while worker is actively running (`Working`).
    let steered = state
        .tasks
        .send_to_task(
            &state,
            &by,
            true,
            &tid,
            "User added requirement: support UTF-8 BOM at start of file.",
            Some("steer"),
        )
        .await
        .unwrap();
    assert_eq!(steered.state, TaskState::Working);
    assert_eq!(prompts.lock().unwrap().len(), 1);
    assert!(prompts.lock().unwrap()[0].contains("UTF-8 BOM"));
    assert_eq!(
        deliveries.lock().unwrap().first().cloned().flatten(),
        Some("steer".to_string())
    );

    // 2. Settle worker (`Done`), then send review rework instructions via `send_to_task` -> reopens warm session!
    task_store
        .transition(
            &tid,
            crate::tasks::domain::TaskChange {
                reopen: false,
                reopen_count: None,
                reopened_ms: None,
                expected_seq: None,
                to: TaskState::Done,
                source: "test".into(),
                note: None,
                summary: Some("Parser complete".into()),
                exit_code: Some(0),
                binding: None,
                session_title: None,
            },
        )
        .await
        .unwrap();

    let resumed = state
        .tasks
        .send_to_task(
            &state,
            &by,
            true,
            &tid,
            "Shepherd Review: handle empty slice in parse_header without panicking.",
            None,
        )
        .await
        .unwrap();
    assert_eq!(resumed.state, TaskState::Working);
    assert_eq!(prompts.lock().unwrap().len(), 2);
    assert!(prompts.lock().unwrap()[1].contains("parse_header"));
}

#[tokio::test]
async fn worker_pool_defaults_apply_model_and_effort_to_tasks_delegate() {
    let state = state();
    let mut req = request();
    req.client_ref = "worker-pool-defaults-1".into();
    req.goal = "Implement #968".into();
    req.coordinator = "codex".into();
    req.model = Some("openai/gpt-6.2-astra".into());
    req.variant = Some("medium".into());
    req.shepherd_pool = vec![ReviewerSpec {
        agent: "codex".into(),
        model: Some("openai/gpt-6.2-astra".into()),
        variant: Some("medium".into()),
        machine: None,
    }];
    req.agent_pool = vec![
        ReviewerSpec {
            agent: "codex".into(),
            model: Some("openai/gpt-6.2-sol".into()),
            variant: Some("xhigh".into()),
            machine: None,
        },
        ReviewerSpec {
            agent: "opencode".into(),
            model: Some("opencode-go/deepseek-v4.1-flash".into()),
            variant: Some("max".into()),
            machine: None,
        },
    ];
    let (mut run, _) = super::store::reserve(&state.db, "owner".into(), req)
        .await
        .unwrap();
    run.state.coder_asid = Some("shepherd-asid-1".into());
    run.state.worker_statuses = vec![
        super::router::CandidateStatus {
            spec: run.request.agent_pool[0].clone(),
            health: "healthy".into(),
            reason: None,
            remaining_pct: Some(50),
        },
        super::router::CandidateStatus {
            spec: run.request.agent_pool[1].clone(),
            health: "healthy".into(),
            reason: None,
            remaining_pct: Some(80),
        },
    ];
    super::store::save_state(&state.db, run.id.clone(), run.state.clone())
        .await
        .unwrap();

    // 1. Omitting agent_id/model/variant inherits Worker #1 (Codex · GPT-6.2-Sol · xhigh).
    let mut bare = crate::tasks::service::DelegateRequest {
        goal: "Subtask A".into(),
        ..Default::default()
    };
    super::apply_worker_pool_defaults(&state.db, Some("shepherd-asid-1"), None, &mut bare, false)
        .await;
    assert_eq!(bare.agent_id.as_deref(), Some("codex"));
    assert_eq!(bare.model.as_deref(), Some("openai/gpt-6.2-sol"));
    assert_eq!(bare.variant.as_deref(), Some("xhigh"));

    // 2. Naming agent_id="opencode" without model/variant inherits OpenCode's configured model & effort.
    let mut by_agent = crate::tasks::service::DelegateRequest {
        goal: "Subtask B".into(),
        agent_id: Some("opencode".into()),
        ..Default::default()
    };
    super::apply_worker_pool_defaults(
        &state.db,
        Some("shepherd-asid-1"),
        None,
        &mut by_agent,
        false,
    )
    .await;
    assert_eq!(
        by_agent.model.as_deref(),
        Some("opencode-go/deepseek-v4.1-flash")
    );
    assert_eq!(by_agent.variant.as_deref(), Some("max"));

    // 3. Naming bare model="gpt-6.2-sol" without variant inherits Worker #1's variant="xhigh".
    let mut bare_model = crate::tasks::service::DelegateRequest {
        goal: "Subtask C".into(),
        agent_id: Some("codex".into()),
        model: Some("gpt-6.2-sol".into()),
        ..Default::default()
    };
    super::apply_worker_pool_defaults(
        &state.db,
        Some("shepherd-asid-1"),
        None,
        &mut bare_model,
        false,
    )
    .await;
    assert_eq!(bare_model.variant.as_deref(), Some("xhigh"));
}
