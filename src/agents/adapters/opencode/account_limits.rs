//! Read-only OpenCode Go account limits reader.
//!
//! Queries `GET https://opencode.ai/zen/go/v1/usage` using existing OpenCode
//! credentials stored locally in `~/.local/share/opencode/opencode.db` (table
//! `credential`, preferring the active `opencode` Console OAuth token and
//! falling back to an `opencode-go` API key) or OpenCode 1.x
//! `~/.local/share/opencode/auth.json`. Never refreshes tokens and never
//! modifies OpenCode's database or files.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::{Client, StatusCode};
use serde_json::Value;

use crate::agents::adapters::antigravity::account_limits::{parse_rfc3339_ms, valid_access_token};
use crate::agents::adapters::deepseek::client::read_capped;
use crate::agents::domain::account_limits::{AccountLimit, AccountLimitWindow, AccountLimits};

const OPENCODE_GO_USAGE_URL: &str = "https://opencode.ai/zen/go/v1/usage";
const MAX_AUTH_FILE_BYTES: usize = 256 * 1024;
const MAX_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_CREDENTIAL_ROWS: usize = 32;
const MAX_CANDIDATES: usize = 3;

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Default)]
pub(crate) struct TestOverrides {
    pub db_path: Option<PathBuf>,
    pub auth_path: Option<PathBuf>,
    pub usage_url: Option<String>,
    pub now_ms: Option<u64>,
    pub store_only: bool,
}

#[derive(Clone)]
struct GoCredential {
    token: String,
    has_refresh_token: bool,
    is_oauth: bool,
}

struct ResolvedCredentials {
    candidates: Vec<GoCredential>,
    saw_expired_oauth: bool,
}

fn json_u64(v: &Value) -> Option<u64> {
    if let Some(n) = v.as_u64() {
        return Some(n);
    }
    let f = v.as_f64()?;
    (f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f <= (u64::MAX as f64)).then_some(f as u64)
}

fn expires_ms_from_cred(cred: &Value) -> Option<u64> {
    let raw = cred.get("expires").and_then(json_u64)?;
    if raw == 0 {
        return None;
    }
    if raw < 100_000_000_000 {
        raw.checked_mul(1000)
    } else {
        Some(raw)
    }
}

fn read_regular_json(path: &Path, max_bytes: usize) -> Option<Value> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > max_bytes as u64 {
        return None;
    }
    let mut buf = Vec::new();
    file.take(max_bytes as u64 + 1).read_to_end(&mut buf).ok()?;
    if buf.len() > max_bytes {
        return None;
    }
    serde_json::from_slice(&buf).ok()
}

fn default_auth_json_path() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed).join("opencode").join("auth.json"));
        }
    }
    dirs::home_dir().map(|h| {
        h.join(".local")
            .join("share")
            .join("opencode")
            .join("auth.json")
    })
}

fn push_cred_from_value(provider: &str, val: &Value, now_ms: u64, out: &mut ResolvedCredentials) {
    let ctype = val
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if ctype == "oauth" && matches!(provider, "opencode" | "opencode-go") {
        let has_refresh = val
            .get("refresh")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if let Some(exp) = expires_ms_from_cred(val) {
            if exp <= now_ms {
                if has_refresh {
                    out.saw_expired_oauth = true;
                }
                return;
            }
        }
        if let Some(token) = val
            .get("access")
            .and_then(Value::as_str)
            .and_then(valid_access_token)
        {
            if !out.candidates.iter().any(|c| c.token == token) {
                out.candidates.push(GoCredential {
                    token,
                    has_refresh_token: has_refresh,
                    is_oauth: true,
                });
            }
        }
    } else if matches!(ctype.as_str(), "key" | "api")
        && matches!(provider, "opencode-go" | "opencode")
    {
        if let Some(token) = val
            .get("key")
            .and_then(Value::as_str)
            .and_then(valid_access_token)
        {
            if !out.candidates.iter().any(|c| c.token == token) {
                out.candidates.push(GoCredential {
                    token,
                    has_refresh_token: false,
                    is_oauth: false,
                });
            }
        }
    }
}

fn read_db_credentials(db_path: Option<&Path>, now_ms: u64) -> ResolvedCredentials {
    let mut out = ResolvedCredentials {
        candidates: Vec::new(),
        saw_expired_oauth: false,
    };
    let conn = match db_path {
        Some(path) => rusqlite::Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .ok(),
        None => crate::search::sources::opencode::open().ok(),
    };
    let Some(conn) = conn else {
        return out;
    };
    let Ok(mut stmt) = conn.prepare(
        "SELECT integration_id, value FROM credential
         WHERE integration_id IN ('opencode', 'opencode-go')
           AND (active = 1 OR active IS NULL)
         ORDER BY COALESCE(active, 0) DESC, time_updated DESC
         LIMIT ?1",
    ) else {
        return out;
    };
    let Ok(rows) = stmt.query_map([MAX_CREDENTIAL_ROWS as i64], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    }) else {
        return out;
    };
    for (provider, raw_val) in rows.flatten() {
        let key = provider.trim().to_ascii_lowercase();
        if let Ok(val) = serde_json::from_str::<Value>(&raw_val) {
            push_cred_from_value(&key, &val, now_ms, &mut out);
        }
    }
    // Try active OAuth console tokens before static API keys (which can expire independently).
    out.candidates.sort_by_key(|c| !c.is_oauth);
    out
}

async fn resolve_credentials(ov: &TestOverrides, now_ms: u64) -> ResolvedCredentials {
    let db_path = ov.db_path.clone();
    let store_only = ov.store_only;
    let mut resolved = if store_only && db_path.is_none() {
        ResolvedCredentials {
            candidates: Vec::new(),
            saw_expired_oauth: false,
        }
    } else {
        tokio::task::spawn_blocking(move || read_db_credentials(db_path.as_deref(), now_ms))
            .await
            .unwrap_or(ResolvedCredentials {
                candidates: Vec::new(),
                saw_expired_oauth: false,
            })
    };

    let auth_path = ov
        .auth_path
        .clone()
        .or_else(|| (!store_only).then(default_auth_json_path).flatten());
    if let Some(path) = auth_path {
        if let Some(Value::Object(map)) = read_regular_json(&path, MAX_AUTH_FILE_BYTES) {
            for provider in ["opencode", "opencode-go"] {
                if let Some(val) = map.get(provider) {
                    push_cred_from_value(provider, val, now_ms, &mut resolved);
                }
            }
        }
    }
    resolved.candidates.sort_by_key(|c| !c.is_oauth);
    resolved.candidates.truncate(MAX_CANDIDATES);
    resolved
}

fn map_window(
    key: &str,
    src: &Value,
    duration_minutes: Option<u64>,
    label: Option<&str>,
) -> Option<(AccountLimitWindow, bool)> {
    let obj = src.as_object()?;
    let used = obj
        .get("percent")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0)?
        .clamp(0.0, 100.0);
    let remaining = (100.0 - used).clamp(0.0, 100.0);
    let resets_at_ms = obj
        .get("resetsAt")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339_ms);
    let status_exhausted = obj
        .get("status")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|s| !s.is_empty() && !s.eq_ignore_ascii_case("ok"));
    let exhausted = status_exhausted || remaining <= 0.0;
    Some((
        AccountLimitWindow {
            id: key.to_owned(),
            label: label.map(str::to_owned),
            unit: "percent".to_owned(),
            used: Some(used),
            limit: Some(100.0),
            remaining: Some(remaining),
            window_duration_minutes: duration_minutes,
            resets_at_ms,
        },
        exhausted,
    ))
}

pub(crate) fn project_go_usage(val: &Value, now_ms: u64) -> Option<AccountLimits> {
    let usage = val.get("usage").and_then(Value::as_object)?;
    let mut windows = Vec::new();
    let mut any_exhausted = false;

    for (key, duration_minutes, label) in [
        ("rolling", Some(300), None),
        ("weekly", Some(10_080), None),
        ("monthly", None, Some("Monthly")),
    ] {
        if let Some(raw) = usage.get(key) {
            if let Some((win, exhausted)) = map_window(key, raw, duration_minutes, label) {
                any_exhausted |= exhausted;
                windows.push(win);
            }
        }
    }

    if windows.is_empty() {
        return None;
    }

    Some(AccountLimits {
        status: "available",
        reason: None,
        observed_at_ms: now_ms,
        ordinary_usage_allowed: Some(!any_exhausted),
        reset_credits: None,
        limits: vec![AccountLimit {
            id: "opencode-go".to_owned(),
            name: Some("OpenCode Go".to_owned()),
            plan_type: Some("Go".to_owned()),
            model_id: None,
            credits: None,
            individual_limit: None,
            spend_control_reached: None,
            limit_reached_reason: any_exhausted.then(|| "quota_exhausted".to_owned()),
            windows,
        }],
    })
}

enum FetchOutcome {
    Json(Value),
    Unauthorized,
    Unavailable,
}

async fn fetch_go_usage(http: &Client, url: &str, token: &str) -> FetchOutcome {
    let resp = match http
        .get(url)
        .bearer_auth(token)
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::USER_AGENT, "muqun-gateway/1.0")
        .send()
        .await
    {
        Ok(r) => r,
        Err(_) => return FetchOutcome::Unavailable,
    };
    let status = resp.status();
    if status == StatusCode::UNAUTHORIZED {
        return FetchOutcome::Unauthorized;
    }
    if !status.is_success() {
        return FetchOutcome::Unavailable;
    }
    let Ok(bytes) = read_capped(resp, MAX_RESPONSE_BYTES).await else {
        return FetchOutcome::Unavailable;
    };
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(val) => FetchOutcome::Json(val),
        Err(_) => FetchOutcome::Unavailable,
    }
}

pub(crate) async fn read_account_limits(
    overrides: Option<&TestOverrides>,
) -> Option<AccountLimits> {
    let default_ov = TestOverrides::default();
    let ov = overrides.unwrap_or(&default_ov);
    let now_ms = ov.now_ms.unwrap_or_else(crate::tasks::domain::now_ms);

    let resolved = resolve_credentials(ov, now_ms).await;
    if resolved.candidates.is_empty() {
        return resolved
            .saw_expired_oauth
            .then(|| AccountLimits::unavailable("temporarily_unavailable"));
    }

    let Ok(http) = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
    else {
        return Some(AccountLimits::unavailable("temporarily_unavailable"));
    };

    let url = ov.usage_url.as_deref().unwrap_or(OPENCODE_GO_USAGE_URL);
    let mut saw_unauth = false;
    let mut saw_refreshable = resolved.saw_expired_oauth;

    for cand in resolved.candidates {
        saw_refreshable |= cand.has_refresh_token;
        match fetch_go_usage(&http, url, &cand.token).await {
            FetchOutcome::Json(val) => {
                if let Some(projected) = project_go_usage(&val, now_ms) {
                    return Some(projected);
                }
            }
            FetchOutcome::Unauthorized => {
                saw_unauth = true;
            }
            FetchOutcome::Unavailable => {}
        }
    }

    let reason = if saw_unauth && !saw_refreshable {
        "not_authenticated"
    } else {
        "temporarily_unavailable"
    };
    Some(AccountLimits::unavailable(reason))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::HeaderMap, routing::get, Json, Router};
    use serde_json::json;

    #[tokio::test]
    async fn reads_opencode_go_usage_preferring_active_console_oauth_over_expired_api_key() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("opencode.db");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE credential (
                id TEXT PRIMARY KEY,
                integration_id TEXT NOT NULL,
                label TEXT,
                value TEXT NOT NULL,
                active INTEGER,
                time_updated INTEGER NOT NULL
            );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO credential VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![
                "c-go-key",
                "opencode-go",
                "API key",
                json!({ "type": "key", "key": "sk-expired-go-key" }).to_string(),
                None::<i64>,
                100i64
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO credential VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![
                "c-oauth",
                "opencode",
                "Example Workspace",
                json!({
                    "type": "oauth",
                    "access": "oc-live-oauth",
                    "refresh": "oc-refresh",
                    "expires": 1_800_000_000_000u64
                })
                .to_string(),
                1i64,
                200i64
            ],
        )
        .unwrap();
        drop(conn);

        let app = Router::new().route(
            "/zen/go/v1/usage",
            get(|headers: HeaderMap| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if auth != "Bearer oc-live-oauth" {
                    return (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({ "error": { "code": "api_key_expired" } })),
                    );
                }
                (
                    StatusCode::OK,
                    Json(json!({
                        "usage": {
                            "rolling": {
                                "status": "ok",
                                "percent": 12,
                                "resetsAt": "2026-11-30T15:26:50.188Z"
                            },
                            "weekly": {
                                "status": "ok",
                                "percent": 5,
                                "resetsAt": "2026-12-07T00:00:00.000Z"
                            },
                            "monthly": {
                                "status": "ok",
                                "percent": 21,
                                "resetsAt": "2026-12-24T08:39:57.000Z"
                            }
                        }
                    })),
                )
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let ov = TestOverrides {
            db_path: Some(db_path),
            usage_url: Some(format!("{base}/zen/go/v1/usage")),
            now_ms: Some(1_795_000_000_000),
            store_only: true,
            ..Default::default()
        };
        let limits = read_account_limits(Some(&ov)).await.unwrap();
        assert_eq!(limits.status, "available");
        assert_eq!(limits.ordinary_usage_allowed, Some(true));
        assert_eq!(limits.limits.len(), 1);

        let bucket = &limits.limits[0];
        assert_eq!(bucket.id, "opencode-go");
        assert_eq!(bucket.name.as_deref(), Some("OpenCode Go"));
        assert_eq!(bucket.plan_type.as_deref(), Some("Go"));
        assert_eq!(bucket.windows.len(), 3);
        assert_eq!(bucket.windows[0].id, "rolling");
        assert_eq!(bucket.windows[0].window_duration_minutes, Some(300));
        assert_eq!(bucket.windows[0].remaining, Some(88.0));
        assert_eq!(bucket.windows[1].id, "weekly");
        assert_eq!(bucket.windows[1].window_duration_minutes, Some(10_080));
        assert_eq!(bucket.windows[1].remaining, Some(95.0));
        assert_eq!(bucket.windows[2].id, "monthly");
        assert_eq!(bucket.windows[2].label.as_deref(), Some("Monthly"));
        assert_eq!(bucket.windows[2].remaining, Some(79.0));

        // Exhausted rolling window marks quota_exhausted.
        let exhausted = project_go_usage(
            &json!({
                "usage": {
                    "rolling": { "status": "limit_reached", "percent": 100, "resetsAt": "2026-11-30T15:26:50.188Z" }
                }
            }),
            1_795_000_000_000,
        )
        .unwrap();
        assert_eq!(exhausted.ordinary_usage_allowed, Some(false));
        assert_eq!(
            exhausted.limits[0].limit_reached_reason.as_deref(),
            Some("quota_exhausted")
        );
        assert!(crate::orchestration::is_account_limits_exhausted(&exhausted, None).is_some());

        server.abort();
    }
}
