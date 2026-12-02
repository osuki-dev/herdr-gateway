//! `agent_config_v1`: the owner reads and changes the agent blocks of this
//! gateway's `config.json` (`GET /api/agents/config`, `PATCH
//! /api/agents/{kind}/config`). Contract in CONTEXT.md, "Agent configuration".
//!
//! These fields choose what this gateway executes, so only the owner may use
//! them: `require_device`, i.e. a paired App or the local desktop (and the
//! admin token only in cleartext mode, where it already acts as the App).
//! A linked computer's token, an agent's MCP token and the admin token in the
//! default encrypted mode are refused. Secrets are write-only and never
//! logged. Changes are written under the cross-process config lock and apply
//! when the gateway next starts.
//!
//! Trust boundary: a path is checked when it is stored (absolute, no `..`, an
//! executable file); what it names at launch is the owner's filesystem's, as
//! for `config.json` itself. Any process of the same OS user can already read
//! the local desktop's token and edit `config.json` directly, so this API adds
//! no reach beyond the owner's account; it keeps remote and agent credentials
//! out.

use std::path::Path;

use axum::{
    extract::{Path as UrlPath, State},
    http::{HeaderMap, StatusCode},
    Json,
};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Map, Value};
use sha2::Sha256;

use crate::{api_error, platform::http::require_device, ApiResult, AppState, Config};

/// Every agent block, in the order the answer lists them.
pub(crate) const KINDS: [&str; 11] = [
    "opencode",
    "deepseek",
    "t3",
    "pi",
    "codex",
    "fx",
    "qoder",
    "copilot",
    "claude",
    "antigravity",
    "cursor",
];

/// Fields answered as `true`/`false` (set or not), never in clear.
fn secrets(kind: &str) -> &'static [&'static str] {
    match kind {
        "deepseek" => &["token", "secret"],
        "t3" => &["token", "pairing_token"],
        _ => &[],
    }
}

/// The fields of each block, exactly as its config struct has them.
fn fields(kind: &str) -> &'static [&'static str] {
    match kind {
        "opencode" => &["enabled", "autostart", "binary"],
        "deepseek" => &["enabled", "autostart", "endpoint", "token", "secret"],
        "t3" => &["enabled", "url", "token", "pairing_token", "runtime_mode"],
        "pi" => &[
            "enabled",
            "binary",
            "session_dir",
            "approvals",
            "idle_timeout_secs",
        ],
        "codex" | "copilot" => &["enabled", "binary"],
        "claude" => &["enabled", "binary", "acp_package", "idle_timeout_secs"],
        "fx" | "qoder" | "antigravity" | "cursor" => &["enabled", "binary", "idle_timeout_secs"],
        _ => &[],
    }
}

fn block<T: Serialize>(value: &T) -> Map<String, Value> {
    match serde_json::to_value(value) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

/// The stored block of `kind`, every field present (absent optionals null).
fn stored(config: &Config, kind: &str) -> Option<Map<String, Value>> {
    let mut map = match kind {
        "opencode" => block(&config.opencode),
        "deepseek" => block(&config.deepseek),
        "t3" => block(&config.t3),
        "pi" => block(&config.pi),
        "codex" => block(&config.codex),
        "fx" => block(&config.fx),
        "qoder" => block(&config.qoder),
        "copilot" => block(&config.copilot),
        "claude" => block(&config.claude),
        "antigravity" => block(&config.antigravity),
        "cursor" => block(&config.cursor),
        _ => return None,
    };
    for field in fields(kind) {
        map.entry(field.to_string()).or_insert(Value::Null);
    }
    map.retain(|key, _| fields(kind).contains(&key.as_str()));
    Some(map)
}

fn parse<T: DeserializeOwned>(map: Map<String, Value>) -> Result<T, String> {
    serde_json::from_value(Value::Object(map)).map_err(|error| error.to_string())
}

/// Put `map` back as `kind`'s block.
fn replace(config: &mut Config, kind: &str, map: Map<String, Value>) -> Result<(), String> {
    match kind {
        "opencode" => config.opencode = parse(map)?,
        "deepseek" => config.deepseek = parse(map)?,
        "t3" => config.t3 = parse(map)?,
        "pi" => config.pi = parse(map)?,
        "codex" => config.codex = parse(map)?,
        "fx" => config.fx = parse(map)?,
        "qoder" => config.qoder = parse(map)?,
        "copilot" => config.copilot = parse(map)?,
        "claude" => config.claude = parse(map)?,
        "antigravity" => config.antigravity = parse(map)?,
        "cursor" => config.cursor = parse(map)?,
        _ => return Err("unknown agent".into()),
    }
    Ok(())
}

/// The key revisions are made with: random per process, so a revision says
/// nothing about a secret to anyone without it (a revision read before a
/// restart is simply stale, and answers `409`).
fn revision_key() -> &'static [u8; 32] {
    static KEY: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    KEY.get_or_init(|| {
        let mut key = [0u8; 32];
        key[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        key[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        key
    })
}

/// The revision of a stored block: a keyed digest (HMAC-SHA256 under
/// [`revision_key`]) of all of it, secrets included, so a change to any field
/// is a new revision while the revision cannot be used to test guesses at a
/// secret.
fn revision(map: &Map<String, Value>) -> String {
    use hmac::{KeyInit as _, Mac as _};
    let mut mac = hmac::Hmac::<Sha256>::new_from_slice(revision_key()).expect("any key length");
    mac.update(Value::Object(map.clone()).to_string().as_bytes());
    crate::platform::http::hex(&mac.finalize().into_bytes()[..16])
}

/// What a client may see of a block, with its [`revision`].
fn answer(kind: &str, map: &Map<String, Value>) -> Map<String, Value> {
    let mut shown = map.clone();
    for secret in secrets(kind) {
        let set = shown
            .get(*secret)
            .is_some_and(|value| value.as_str().is_some_and(|s| !s.is_empty()));
        shown.insert(secret.to_string(), json!(set));
    }
    shown.insert("revision".into(), json!(revision(map)));
    shown
}

fn invalid(field: &str, message: &str) -> (StatusCode, Json<Value>) {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error": {"code": "invalid_field", "field": field, "message": message}})),
    )
}

fn text<'a>(
    field: &str,
    value: &'a Value,
    max: usize,
) -> Result<&'a str, (StatusCode, Json<Value>)> {
    let text = value
        .as_str()
        .ok_or_else(|| invalid(field, "must be a string or null"))?;
    if text.is_empty() || text.len() > max || text.chars().any(char::is_control) {
        return Err(invalid(
            field,
            &format!("must be 1-{max} characters without control characters"),
        ));
    }
    Ok(text)
}

fn absolute(field: &str, text: &str) -> Result<std::path::PathBuf, (StatusCode, Json<Value>)> {
    let expanded = match text.strip_prefix("~/") {
        Some(rest) => dirs::home_dir()
            .ok_or_else(|| invalid(field, "no home directory to expand ~ against"))?
            .join(rest),
        None => text.into(),
    };
    if !expanded.is_absolute() || expanded.components().any(|c| c.as_os_str() == "..") {
        return Err(invalid(field, "must be an absolute path without .."));
    }
    Ok(expanded)
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

fn valid_url(field: &str, text: &str) -> Result<(), (StatusCode, Json<Value>)> {
    let url = reqwest::Url::parse(text).map_err(|_| invalid(field, "must be a URL"))?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(invalid(
            field,
            "must be an http(s) URL with a host and no credentials",
        ));
    }
    Ok(())
}

/// An npm package spec as `npx` takes it: `[@scope/]name[@version]`, nothing
/// a shell or npm would read as an option, a path or a URL.
fn valid_package(text: &str) -> bool {
    let name_char = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c);
    let (name, version) = match text.strip_prefix('@') {
        Some(rest) => match rest.split_once('@') {
            Some((name, version)) => (format!("@{name}"), Some(version)),
            None => (text.to_owned(), None),
        },
        None => match text.split_once('@') {
            Some((name, version)) => (name.to_owned(), Some(version)),
            None => (text.to_owned(), None),
        },
    };
    let bare = name.strip_prefix('@').unwrap_or(&name);
    let parts: Vec<&str> = bare.split('/').collect();
    let names_ok = match (name.starts_with('@'), parts.as_slice()) {
        (true, [scope, package]) => [scope, package].iter().all(|part| {
            !part.is_empty() && !part.starts_with(['.', '-', '_']) && part.chars().all(name_char)
        }),
        (false, [package]) => {
            !package.is_empty()
                && !package.starts_with(['.', '-', '_'])
                && package.chars().all(name_char)
        }
        _ => false,
    };
    let version_ok = version.is_none_or(|v| {
        !v.is_empty()
            && !v.starts_with('-')
            && v.chars()
                .all(|c| c.is_ascii_alphanumeric() || ".-+^~<>=*".contains(c))
    });
    text.len() <= 214 && names_ok && version_ok
}

/// `value` checked as `field` of `kind`, as it will be stored.
fn checked(kind: &str, field: &str, value: &Value) -> Result<Value, (StatusCode, Json<Value>)> {
    if !fields(kind).contains(&field) {
        return Err(invalid(field, "not a field of this agent"));
    }
    match field {
        "enabled" | "autostart" => value
            .as_bool()
            .map(Value::Bool)
            .ok_or_else(|| invalid(field, "must be true or false")),
        "idle_timeout_secs" => match value.as_u64() {
            Some(secs) if (60..=7 * 24 * 3600).contains(&secs) => Ok(json!(secs)),
            _ => Err(invalid(
                field,
                "must be a whole number of seconds from 60 to 604800",
            )),
        },
        "approvals" => match value.as_str() {
            Some(mode @ ("ask" | "never")) => Ok(json!(mode)),
            _ => Err(invalid(field, "must be ask or never")),
        },
        _ if value.is_null() => Ok(Value::Null),
        "binary" => {
            let path = absolute(field, text(field, value, 4096)?)?;
            if !is_executable(&path) {
                return Err(invalid(field, "must be an executable file"));
            }
            Ok(json!(path))
        }
        "session_dir" => {
            let path = absolute(field, text(field, value, 4096)?)?;
            if !path.is_dir() {
                return Err(invalid(field, "must be an existing directory"));
            }
            Ok(json!(path))
        }
        "acp_package" => {
            let package = text(field, value, 214)?;
            if !valid_package(package) {
                return Err(invalid(
                    field,
                    "must be an npm package name, optionally @version",
                ));
            }
            Ok(json!(package))
        }
        "url" | "endpoint" => {
            let url = text(field, value, 2048)?;
            valid_url(field, url)?;
            Ok(json!(url.trim_end_matches('/')))
        }
        "runtime_mode" => match value.as_str() {
            Some(mode @ ("full-access" | "approval-required" | "auto-accept-edits" | "auto")) => {
                Ok(json!(mode))
            }
            _ => Err(invalid(
                field,
                "must be full-access, approval-required, auto-accept-edits or auto",
            )),
        },
        // Secrets: an opaque token, never echoed back.
        _ => {
            let secret = text(field, value, 4096)?;
            if secret.chars().any(char::is_whitespace) {
                return Err(invalid(field, "must not contain whitespace"));
            }
            Ok(json!(secret))
        }
    }
}

fn config_file(state: &AppState) -> ApiResult<&Path> {
    state.peers.config_path().ok_or_else(|| {
        api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "config_unavailable",
            "this gateway has no configuration file to change",
        )
    })
}

fn read_config(path: &Path) -> ApiResult<Config> {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or_else(|| {
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "config_unreadable",
                "the configuration file could not be read",
            )
        })
}

pub(crate) async fn get_config(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    require_device(&state, &headers)?;
    let config = read_config(config_file(&state)?)?;
    let agents: Map<String, Value> = KINDS
        .iter()
        .filter_map(|kind| {
            let map = stored(&config, kind)?;
            Some((kind.to_string(), Value::Object(answer(kind, &map))))
        })
        .collect();
    Ok(Json(json!({ "agents": agents })))
}

pub(crate) async fn patch_config(
    State(state): State<AppState>,
    UrlPath(kind): UrlPath<String>,
    headers: HeaderMap,
    Json(body): Json<Map<String, Value>>,
) -> ApiResult<Json<Value>> {
    require_device(&state, &headers)?;
    if !KINDS.contains(&kind.as_str()) {
        return Err(api_error(
            StatusCode::NOT_FOUND,
            "unknown_agent",
            "no agent of that kind",
        ));
    }
    let mut revision = None;
    let mut changes = Vec::new();
    for (field, value) in body {
        if field == "revision" {
            revision = value.as_str().map(str::to_owned);
            continue;
        }
        let value = checked(&kind, &field, &value)?;
        changes.push((field, value));
    }
    let path = config_file(&state)?.to_owned();
    let stored = tokio::task::spawn_blocking(move || -> ApiResult<Map<String, Value>> {
        let _writer = crate::platform::store::acquire_config_lock(&path).map_err(|_| {
            api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "config_locked",
                "another change to the configuration is being written",
            )
        })?;
        let mut config = read_config(&path)?;
        let mut map = stored(&config, &kind).unwrap_or_default();
        if revision.is_some_and(|wanted| answer(&kind, &map)["revision"] != wanted) {
            return Err(api_error(
                StatusCode::CONFLICT,
                "config_changed",
                "this agent's configuration changed since it was read",
            ));
        }
        for (field, value) in changes {
            map.insert(field, value);
        }
        // Absent optionals stay absent in the file.
        map.retain(|_, value| !value.is_null());
        replace(&mut config, &kind, map).map_err(|message| invalid("config", &message))?;
        let bytes = serde_json::to_vec_pretty(&config).map_err(|_| {
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "config_unwritable",
                "the configuration could not be written",
            )
        })?;
        crate::platform::store::write_secret_file(&path, &bytes).map_err(|_| {
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "config_unwritable",
                "the configuration could not be written",
            )
        })?;
        Ok(answer(&kind, &stored(&config, &kind).unwrap_or_default()))
    })
    .await
    .map_err(|_| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "config_unwritable",
            "the configuration could not be written",
        )
    })??;
    let mut stored = stored;
    // Agent runtimes read their block once, at start.
    stored.insert("restart_required".into(), json!(true));
    Ok(Json(Value::Object(stored)))
}

#[cfg(test)]
mod tests {
    use axum::{body::Body, http::Request, Router};
    use tower::ServiceExt as _;

    use super::*;
    use crate::test_support::{test_device, test_peer_device, test_state};

    /// A state whose configuration lives in `dir`, as a running gateway's does.
    fn state_with_file(dir: &Path) -> (AppState, std::path::PathBuf) {
        let mut state = test_state(
            "admin",
            vec![
                test_device("app-1", "app-token"),
                test_peer_device("peer-1", "peer-token"),
            ],
        );
        let path = dir.join("config.json");
        std::fs::write(&path, serde_json::to_vec(&state.config).unwrap()).unwrap();
        state.peers = std::sync::Arc::new(crate::fleet::peers::PeerService::new(
            std::sync::Arc::new(crate::fleet::peers_sqlite::SqlitePeerStore::new(
                state.db.clone(),
            )),
            &crate::platform::config::FleetConfig::default(),
            Some(path.clone()),
            std::sync::Arc::new(crate::fleet::peers::PeerPresence::default()),
        ));
        (state, path)
    }

    /// A request from loopback, through the local desktop's gate, as a
    /// running gateway serves it.
    async fn call(
        state: &AppState,
        method: &str,
        uri: &str,
        token: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap();
        request.extensions_mut().insert(axum::extract::ConnectInfo(
            "127.0.0.1:5000".parse::<std::net::SocketAddr>().unwrap(),
        ));
        let response = crate::platform::routes::mount(Router::new())
            .layer(axum::middleware::from_fn(
                crate::platform::local_client::gate,
            ))
            .with_state(state.clone())
            .oneshot(request)
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn the_owner_changes_an_agent_block_and_a_linked_computer_cannot_read_it() {
        let dir = tempfile::tempdir().unwrap();
        let (state, path) = state_with_file(dir.path());

        // A linked computer's token reaches neither verb.
        let (status, _) = call(&state, "GET", "/api/agents/config", "peer-token", None).await;
        assert!(status.is_client_error(), "{status}");
        let (status, _) = call(
            &state,
            "PATCH",
            "/api/agents/deepseek/config",
            "peer-token",
            Some(json!({ "endpoint": "http://127.0.0.1:1" })),
        )
        .await;
        assert!(status.is_client_error(), "{status}");

        let (status, read) = call(&state, "GET", "/api/agents/config", "app-token", None).await;
        assert_eq!(status, StatusCode::OK, "{read}");
        let revision = read["agents"]["deepseek"]["revision"].clone();
        assert_eq!(read["agents"]["deepseek"]["token"], false);

        let (status, stored) = call(
            &state,
            "PATCH",
            "/api/agents/deepseek/config",
            "app-token",
            Some(json!({
                "revision": revision,
                "enabled": true,
                "endpoint": "http://127.0.0.1:3080/",
                "token": "s3cr3t-value"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{stored}");
        assert_eq!(stored["endpoint"], "http://127.0.0.1:3080");
        assert_eq!(stored["token"], true, "a secret is never answered in clear");
        assert!(!stored.to_string().contains("s3cr3t-value"));
        let file: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(file["deepseek"]["token"], "s3cr3t-value");
        assert_eq!(file["deepseek"]["enabled"], true);

        // The revision read before that change no longer applies.
        let (status, body) = call(
            &state,
            "PATCH",
            "/api/agents/deepseek/config",
            "app-token",
            Some(json!({ "revision": revision, "autostart": false })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"]["code"], "config_changed");
    }

    /// Only the owner's App and the local desktop reconfigure agents: not a
    /// linked computer, not an agent's own MCP token (it could otherwise
    /// swap its binary or widen its permissions), not the admin token in
    /// the default encrypted mode.
    #[tokio::test]
    async fn only_the_owners_app_and_the_local_desktop_reconfigure_agents() {
        let dir = tempfile::tempdir().unwrap();
        let (mut state, _) = state_with_file(dir.path());
        crate::platform::local_client::set_token_for_test("local-secret");
        let agent_token = state
            .mcp_tokens
            .issue(
                crate::mcp::tokens::TokenBinding::Runtime {
                    agent_id: "claude".into(),
                },
                "claude".into(),
                60_000,
            )
            .await
            .unwrap()
            .token;
        let patch = || Some(json!({ "runtime_mode": "full-access" }));
        for token in ["peer-token", agent_token.as_str()] {
            for (method, uri, body) in [
                ("GET", "/api/agents/config", None),
                ("PATCH", "/api/agents/t3/config", patch()),
            ] {
                let (status, answer) = call(&state, method, uri, token, body).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}: {answer}");
            }
        }
        for token in ["app-token", "local-secret"] {
            let (status, answer) =
                call(&state, "PATCH", "/api/agents/t3/config", token, patch()).await;
            assert_eq!(status, StatusCode::OK, "{answer}");
        }
        state.config.transport_encryption = crate::TransportEncryptionMode::Required;
        let (status, answer) =
            call(&state, "PATCH", "/api/agents/t3/config", "admin", patch()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{answer}");
    }

    /// The revision tells a change to a secret from none, but is keyed: it
    /// is not a digest anyone could recompute to test a guess at the secret.
    #[tokio::test]
    async fn a_secret_changes_the_revision_without_the_revision_revealing_it() {
        let dir = tempfile::tempdir().unwrap();
        let (state, _) = state_with_file(dir.path());
        let before = call(&state, "GET", "/api/agents/config", "app-token", None)
            .await
            .1["agents"]["t3"]
            .clone();
        let (status, _) = call(
            &state,
            "PATCH",
            "/api/agents/t3/config",
            "app-token",
            Some(json!({ "revision": before["revision"], "pairing_token": "guessable" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let after = call(&state, "GET", "/api/agents/config", "app-token", None)
            .await
            .1["agents"]["t3"]
            .clone();
        assert_eq!(after["pairing_token"], true);
        assert_ne!(after["revision"], before["revision"]);
        let mut guess = after.as_object().unwrap().clone();
        guess.remove("revision");
        guess.insert("pairing_token".into(), json!("guessable"));
        guess.insert("token".into(), Value::Null);
        use sha2::Digest as _;
        let unkeyed = crate::platform::http::hex(
            &Sha256::digest(Value::Object(guess).to_string().as_bytes())[..16],
        );
        assert_ne!(after["revision"], unkeyed);

        // A change to only a secret still fences a writer with the old revision.
        let (status, _) = call(
            &state,
            "PATCH",
            "/api/agents/t3/config",
            "app-token",
            Some(json!({ "revision": before["revision"], "enabled": true })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn a_field_that_would_run_something_unexpected_is_refused_and_nothing_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let (state, path) = state_with_file(dir.path());
        let before = std::fs::read(&path).unwrap();
        for (kind, body, field) in [
            ("claude", json!({ "binary": "relative/claude" }), "binary"),
            (
                "claude",
                json!({ "binary": "/nonexistent/claude" }),
                "binary",
            ),
            (
                "claude",
                json!({ "acp_package": "--registry=http://evil" }),
                "acp_package",
            ),
            ("claude", json!({ "acp_package": "../pkg" }), "acp_package"),
            ("t3", json!({ "url": "http://user:pw@host:1" }), "url"),
            ("pi", json!({ "approvals": "sometimes" }), "approvals"),
            (
                "codex",
                json!({ "idle_timeout_secs": 600 }),
                "idle_timeout_secs",
            ),
        ] {
            let (status, answer) = call(
                &state,
                "PATCH",
                &format!("/api/agents/{kind}/config"),
                "app-token",
                Some(body.clone()),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{kind} {body}: {answer}");
            assert_eq!(answer["error"]["code"], "invalid_field");
            assert_eq!(answer["error"]["field"], field, "{body}");
        }
        assert_eq!(std::fs::read(&path).unwrap(), before);

        let (status, stored) = call(
            &state,
            "PATCH",
            "/api/agents/claude/config",
            "app-token",
            Some(json!({ "acp_package": "@agentclientprotocol/claude-agent-acp@0.31.1" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{stored}");
        assert_eq!(
            stored["acp_package"],
            "@agentclientprotocol/claude-agent-acp@0.31.1"
        );
    }
}
