//! Read-only Cursor account limits reader.
//!
//! Reads the existing Cursor CLI OAuth access token from `~/.config/cursor/auth.json`
//! (or Linux Secret Service `service=cursor-credentials, account=cursor-user` when
//! `auth.json` delegates to `os-secret-store`), then queries Cursor's read-only
//! DashboardService Connect-JSON RPCs (`GetCurrentPeriodUsage`, `GetPlanInfo`,
//! `GetHardLimit`) on `https://api2.cursor.sh`. Never refreshes tokens, never writes
//! to disk or keyring, and never triggers macOS Keychain prompts or browser sign-in.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use reqwest::{Client, StatusCode};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::agents::adapters::antigravity::account_limits::valid_access_token;
use crate::agents::adapters::deepseek::client::read_capped;
use crate::agents::domain::account_limits::{
    AccountLimit, AccountLimitWindow, AccountLimits, IndividualLimit,
};

const CURSOR_API_BASE: &str = "https://api2.cursor.sh";
const USAGE_PATH: &str = "/aiserver.v1.DashboardService/GetCurrentPeriodUsage";
const PLAN_PATH: &str = "/aiserver.v1.DashboardService/GetPlanInfo";
const HARD_LIMIT_PATH: &str = "/aiserver.v1.DashboardService/GetHardLimit";

const MAX_AUTH_FILE_BYTES: usize = 64 * 1024;
const MAX_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_JWT_PAYLOAD_BYTES: usize = 16 * 1024;

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Default)]
pub(crate) struct TestOverrides {
    pub auth_file: Option<PathBuf>,
    pub api_base: Option<String>,
    pub now_ms: Option<u64>,
    pub file_only: bool,
}

#[derive(Debug, Clone)]
enum CredentialState {
    Ready {
        access_token: String,
        has_refresh_token: bool,
    },
    Expired {
        has_refresh_token: bool,
    },
    Missing,
}

fn bounded_str(v: &Value, max_chars: usize) -> Option<String> {
    let trimmed = v.as_str()?.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(max_chars).collect())
}

fn json_u64(v: &Value) -> Option<u64> {
    if let Some(u) = v.as_u64() {
        return Some(u);
    }
    if let Some(s) = v.as_str() {
        return s.trim().parse::<u64>().ok();
    }
    let f = v.as_f64()?;
    if f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f <= (u64::MAX as f64) {
        Some(f as u64)
    } else {
        None
    }
}

fn epoch_ms_from_value(v: &Value) -> Option<u64> {
    let raw = json_u64(v)?;
    if raw == 0 {
        return None;
    }
    let ms = if raw < 100_000_000_000 {
        raw.checked_mul(1000)?
    } else {
        raw
    };
    (ms <= 8_640_000_000_000_000).then_some(ms)
}

fn jwt_expiry_ms(token: &str) -> Option<u64> {
    let mut parts = token.split('.');
    let _header = parts.next()?;
    let payload = parts.next()?;
    let _sig = parts.next()?;
    if parts.next().is_some() || payload.len() > MAX_JWT_PAYLOAD_BYTES {
        return None;
    }
    let decoded = URL_SAFE_NO_PAD.decode(payload).ok()?;
    if decoded.len() > MAX_JWT_PAYLOAD_BYTES {
        return None;
    }
    let claims: Value = serde_json::from_slice(&decoded).ok()?;
    epoch_ms_from_value(claims.get("exp")?)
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

fn parse_credential_json(val: &Value, now_ms: u64) -> CredentialState {
    let Some(obj) = val.as_object() else {
        return CredentialState::Missing;
    };
    let access_token = obj
        .get("accessToken")
        .or_else(|| obj.get("access_token"))
        .and_then(Value::as_str)
        .and_then(valid_access_token);
    let has_refresh_token = obj
        .get("refreshToken")
        .or_else(|| obj.get("refresh_token"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());

    let Some(access_token) = access_token else {
        if has_refresh_token {
            return CredentialState::Expired {
                has_refresh_token: true,
            };
        }
        return CredentialState::Missing;
    };

    if let Some(exp_ms) = jwt_expiry_ms(&access_token) {
        if exp_ms <= now_ms {
            return CredentialState::Expired { has_refresh_token };
        }
    }

    CredentialState::Ready {
        access_token,
        has_refresh_token,
    }
}

fn candidate_auth_files(overrides: &TestOverrides) -> Vec<PathBuf> {
    if let Some(path) = &overrides.auth_file {
        return vec![path.clone()];
    }
    let mut paths = Vec::new();
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            paths.push(PathBuf::from(trimmed).join("cursor").join("auth.json"));
        }
    }
    if let Some(home) = dirs::home_dir() {
        let dot_config = home.join(".config").join("cursor").join("auth.json");
        if !paths.contains(&dot_config) {
            paths.push(dot_config);
        }
        #[cfg(target_os = "macos")]
        {
            paths.push(
                home.join("Library")
                    .join("Application Support")
                    .join("cursor")
                    .join("auth.json"),
            );
        }
    }
    paths
}

async fn resolve_credential(
    overrides: &TestOverrides,
    now_ms: u64,
    stop: &CancellationToken,
) -> CredentialState {
    let mut saw_os_store = false;
    let mut saw_expired_refresh = false;

    for path in candidate_auth_files(overrides) {
        let Some(val) = read_regular_json(&path, MAX_AUTH_FILE_BYTES) else {
            continue;
        };
        if val.get("storedIn").and_then(Value::as_str) == Some("os-secret-store") {
            saw_os_store = true;
        }
        match parse_credential_json(&val, now_ms) {
            CredentialState::Ready {
                access_token,
                has_refresh_token,
            } => {
                return CredentialState::Ready {
                    access_token,
                    has_refresh_token,
                };
            }
            CredentialState::Expired {
                has_refresh_token: true,
            } => saw_expired_refresh = true,
            CredentialState::Expired {
                has_refresh_token: false,
            }
            | CredentialState::Missing => {}
        }
    }

    #[cfg(target_os = "linux")]
    if !overrides.file_only && (saw_os_store || overrides.auth_file.is_none()) {
        for (service, attr_key, attr_val) in [
            ("cursor-credentials", "account", "cursor-user"),
            ("cursor-credentials", "username", "cursor-user"),
        ] {
            if let Some(raw) =
                crate::agents::adapters::antigravity::account_limits::read_secret_tool_attr(
                    service, attr_key, attr_val, stop,
                )
                .await
            {
                if let Ok(val) = serde_json::from_slice::<Value>(&raw) {
                    match parse_credential_json(&val, now_ms) {
                        CredentialState::Ready {
                            access_token,
                            has_refresh_token,
                        } => {
                            return CredentialState::Ready {
                                access_token,
                                has_refresh_token,
                            };
                        }
                        CredentialState::Expired { has_refresh_token } => {
                            return CredentialState::Expired { has_refresh_token };
                        }
                        CredentialState::Missing => {}
                    }
                }
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    let _ = (saw_os_store, stop);

    if saw_expired_refresh {
        CredentialState::Expired {
            has_refresh_token: true,
        }
    } else {
        CredentialState::Missing
    }
}

enum RpcOutcome {
    Json(Value),
    Unauthorized,
    Unavailable,
}

async fn post_connect_json(http: &Client, url: &str, token: &str, body: &Value) -> RpcOutcome {
    let resp = match http
        .post(url)
        .bearer_auth(token)
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header("connect-protocol-version", "1")
        .header(reqwest::header::USER_AGENT, "muqun-gateway")
        .json(body)
        .send()
        .await
    {
        Ok(r) => r,
        Err(_) => return RpcOutcome::Unavailable,
    };
    let status = resp.status();
    if status == StatusCode::UNAUTHORIZED {
        return RpcOutcome::Unauthorized;
    }
    if !status.is_success() {
        return RpcOutcome::Unavailable;
    }
    let Ok(bytes) = read_capped(resp, MAX_RESPONSE_BYTES).await else {
        return RpcOutcome::Unavailable;
    };
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(v) => RpcOutcome::Json(v),
        Err(_) => RpcOutcome::Unavailable,
    }
}

fn cents_to_usd_string(cents: f64) -> String {
    format!("${:.2}", (cents / 100.0).max(0.0))
}

fn percent_window(
    id: &str,
    label: &str,
    used_percent: f64,
    resets_at_ms: Option<u64>,
) -> AccountLimitWindow {
    let used = used_percent.clamp(0.0, 100.0);
    let remaining = (100.0 - used).clamp(0.0, 100.0);
    AccountLimitWindow {
        id: id.to_owned(),
        label: Some(label.to_owned()),
        unit: "percent".to_owned(),
        used: Some(used),
        limit: Some(100.0),
        remaining: Some(remaining),
        window_duration_minutes: None,
        resets_at_ms,
    }
}

fn extract_spend_limit(
    usage: &Value,
    resets_at_ms: Option<u64>,
) -> (Option<IndividualLimit>, Option<bool>) {
    let Some(sl) = usage.get("spendLimitUsage").and_then(Value::as_object) else {
        return (None, None);
    };
    let limit_cents = sl
        .get("individualLimit")
        .or_else(|| sl.get("pooledLimit"))
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v > 0.0);
    let used_cents = sl
        .get("individualUsed")
        .or_else(|| sl.get("pooledUsed"))
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0);
    let (Some(limit_c), Some(used_c)) = (limit_cents, used_cents) else {
        return (None, None);
    };
    let remaining_pct = ((limit_c - used_c).max(0.0) / limit_c * 100.0).clamp(0.0, 100.0);
    let reached = used_c >= limit_c;
    (
        Some(IndividualLimit {
            used: Some(cents_to_usd_string(used_c)),
            limit: Some(cents_to_usd_string(limit_c)),
            remaining_percent: Some(remaining_pct),
            resets_at_ms,
        }),
        Some(reached),
    )
}

pub(crate) fn project_limits(
    usage: &Value,
    plan: Option<&Value>,
    hard_limit: Option<&Value>,
    now_ms: u64,
) -> Option<AccountLimits> {
    let plan_type = plan
        .and_then(|p| p.pointer("/planInfo/planName"))
        .and_then(|v| bounded_str(v, 64));

    let resets_at_ms = usage
        .get("billingCycleEnd")
        .and_then(epoch_ms_from_value)
        .or_else(|| {
            plan.and_then(|p| p.pointer("/planInfo/billingCycleEnd"))
                .and_then(epoch_ms_from_value)
        });

    let plan_usage = usage.get("planUsage").and_then(Value::as_object);
    let total_pct = plan_usage
        .and_then(|p| p.get("totalPercentUsed"))
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0);
    let auto_pct = plan_usage
        .and_then(|p| p.get("autoPercentUsed"))
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0);
    let api_pct = plan_usage
        .and_then(|p| p.get("apiPercentUsed"))
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0);

    let mut windows = Vec::new();
    if let Some(pct) = total_pct {
        windows.push(percent_window(
            "cursor-total",
            "Included total",
            pct,
            resets_at_ms,
        ));
    }
    if let Some(pct) = auto_pct {
        windows.push(percent_window(
            "cursor-auto",
            "Auto & Composer",
            pct,
            resets_at_ms,
        ));
    }
    if let Some(pct) = api_pct {
        windows.push(percent_window(
            "cursor-api",
            "Named API models",
            pct,
            resets_at_ms,
        ));
    }

    if windows.is_empty() {
        if let Some(pu) = plan_usage {
            let included = pu
                .get("includedSpend")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v >= 0.0);
            let limit = pu
                .get("limit")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v > 0.0);
            if let (Some(inc), Some(lim)) = (included, limit) {
                windows.push(percent_window(
                    "cursor-included",
                    "Included usage",
                    (inc / lim * 100.0).clamp(0.0, 100.0),
                    resets_at_ms,
                ));
            }
        }
    }

    let (individual_limit, spend_reached) = extract_spend_limit(usage, resets_at_ms);
    if windows.is_empty() && individual_limit.is_none() && plan_type.is_none() {
        return None;
    }

    let no_usage_based_allowed = hard_limit
        .and_then(|h| h.get("noUsageBasedAllowed"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let included_exhausted = match (total_pct, auto_pct, api_pct) {
        (Some(t), _, _) if t >= 99.5 => true,
        (_, Some(a), Some(api)) if a >= 99.5 && api >= 99.5 => true,
        (None, None, None) => windows
            .iter()
            .any(|w| w.remaining.is_some_and(|r| r <= 0.5)),
        _ => false,
    };

    let overage_blocked = no_usage_based_allowed || spend_reached == Some(true);
    let blocked = included_exhausted && overage_blocked;

    Some(AccountLimits {
        status: "available",
        reason: None,
        observed_at_ms: now_ms,
        ordinary_usage_allowed: Some(!blocked),
        reset_credits: None,
        limits: vec![AccountLimit {
            id: "cursor".to_owned(),
            name: Some("Cursor".to_owned()),
            plan_type,
            model_id: None,
            credits: None,
            individual_limit,
            spend_control_reached: if blocked { Some(true) } else { spend_reached },
            limit_reached_reason: blocked.then(|| "quota_exhausted".to_owned()),
            windows,
        }],
    })
}

pub(crate) async fn read_account_limits(
    stop: &CancellationToken,
    overrides: Option<&TestOverrides>,
) -> AccountLimits {
    let default_ov = TestOverrides::default();
    let ov = overrides.unwrap_or(&default_ov);
    let now_ms = ov.now_ms.unwrap_or_else(crate::tasks::domain::now_ms);

    let (access_token, has_refresh_token) = match resolve_credential(ov, now_ms, stop).await {
        CredentialState::Ready {
            access_token,
            has_refresh_token,
        } => (access_token, has_refresh_token),
        CredentialState::Expired { has_refresh_token } => {
            return AccountLimits::unavailable(if has_refresh_token {
                "temporarily_unavailable"
            } else {
                "not_authenticated"
            });
        }
        CredentialState::Missing => return AccountLimits::unavailable("not_authenticated"),
    };

    let Ok(http) = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
    else {
        return AccountLimits::unavailable("temporarily_unavailable");
    };

    let base = ov
        .api_base
        .as_deref()
        .unwrap_or(CURSOR_API_BASE)
        .trim_end_matches('/');
    let usage_url = format!("{base}{USAGE_PATH}");
    let plan_url = format!("{base}{PLAN_PATH}");
    let hard_limit_url = format!("{base}{HARD_LIMIT_PATH}");
    let empty_body = json!({});

    let fetch_all = async {
        tokio::join!(
            post_connect_json(&http, &usage_url, &access_token, &empty_body),
            post_connect_json(&http, &plan_url, &access_token, &empty_body),
            post_connect_json(&http, &hard_limit_url, &access_token, &empty_body),
        )
    };

    let (usage_out, plan_out, hard_out) = tokio::select! {
        _ = stop.cancelled() => return AccountLimits::unavailable("temporarily_unavailable"),
        triple = fetch_all => triple,
    };

    if matches!(usage_out, RpcOutcome::Unauthorized) && matches!(plan_out, RpcOutcome::Unauthorized)
    {
        return AccountLimits::unavailable(if has_refresh_token {
            "temporarily_unavailable"
        } else {
            "not_authenticated"
        });
    }

    let RpcOutcome::Json(usage_val) = usage_out else {
        return AccountLimits::unavailable(if matches!(usage_out, RpcOutcome::Unauthorized) {
            if has_refresh_token {
                "temporarily_unavailable"
            } else {
                "not_authenticated"
            }
        } else {
            "temporarily_unavailable"
        });
    };
    let plan_val = match plan_out {
        RpcOutcome::Json(v) => Some(v),
        _ => None,
    };
    let hard_val = match hard_out {
        RpcOutcome::Json(v) => Some(v),
        _ => None,
    };

    let Some(projected) = project_limits(&usage_val, plan_val.as_ref(), hard_val.as_ref(), now_ms)
    else {
        return AccountLimits::unavailable("temporarily_unavailable");
    };

    projected
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::HeaderMap, routing::post, Json, Router};

    fn fake_jwt(exp_secs: u64) -> String {
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"HS256","typ":"JWT"}"#);
        let payload = URL_SAFE_NO_PAD.encode(format!(r#"{{"exp":{exp_secs}}}"#).as_bytes());
        format!("{header}.{payload}.sig")
    }

    #[tokio::test]
    async fn fetches_cursor_plan_windows_and_exhaustion_state() {
        let dir = tempfile::tempdir().unwrap();
        let auth_path = dir.path().join("auth.json");
        let token = fake_jwt(1_800_000_000);
        std::fs::write(
            &auth_path,
            serde_json::to_vec(&json!({
                "accessToken": token,
                "refreshToken": "refresh-tok"
            }))
            .unwrap(),
        )
        .unwrap();

        let expected_auth = format!("Bearer {token}");
        let app = Router::new()
            .route(
                USAGE_PATH,
                post(move |headers: HeaderMap| {
                    let expected = expected_auth.clone();
                    async move {
                        assert_eq!(
                            headers.get("authorization").and_then(|v| v.to_str().ok()),
                            Some(expected.as_str())
                        );
                        assert_eq!(
                            headers
                                .get("connect-protocol-version")
                                .and_then(|v| v.to_str().ok()),
                            Some("1")
                        );
                        Json(json!({
                            "billingCycleStart": "1793526286000",
                            "billingCycleEnd": "1796118286000",
                            "planUsage": {
                                "includedSpend": 7000,
                                "limit": 7000,
                                "autoPercentUsed": 99.02,
                                "apiPercentUsed": 100.0,
                                "totalPercentUsed": 99.09
                            },
                            "spendLimitUsage": {
                                "limitType": "user",
                                "individualLimit": 5000,
                                "individualUsed": 1250
                            }
                        }))
                    }
                }),
            )
            .route(
                PLAN_PATH,
                post(|| async {
                    Json(json!({
                        "planInfo": {
                            "planName": "Pro+",
                            "price": "$60/mo",
                            "billingCycleEnd": "1796118286000"
                        }
                    }))
                }),
            )
            .route(
                HARD_LIMIT_PATH,
                post(|| async { Json(json!({ "noUsageBasedAllowed": true })) }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let stop = CancellationToken::new();
        let ov = TestOverrides {
            auth_file: Some(auth_path),
            api_base: Some(base),
            now_ms: Some(1_795_000_000_000),
            file_only: true,
        };
        let limits = read_account_limits(&stop, Some(&ov)).await;
        assert_eq!(limits.status, "available");
        assert_eq!(limits.ordinary_usage_allowed, Some(true));
        assert_eq!(limits.limits.len(), 1);

        let bucket = &limits.limits[0];
        assert_eq!(bucket.id, "cursor");
        assert_eq!(bucket.plan_type.as_deref(), Some("Pro+"));
        assert_eq!(bucket.windows.len(), 3);
        assert_eq!(bucket.windows[0].id, "cursor-total");
        assert!((bucket.windows[0].remaining.unwrap() - 0.91).abs() < 0.01);
        assert_eq!(bucket.windows[0].resets_at_ms, Some(1_796_118_286_000));
        assert_eq!(bucket.windows[1].id, "cursor-auto");
        assert_eq!(bucket.windows[2].id, "cursor-api");
        assert_eq!(bucket.windows[2].remaining, Some(0.0));

        let spend = bucket.individual_limit.as_ref().unwrap();
        assert_eq!(spend.used.as_deref(), Some("$12.50"));
        assert_eq!(spend.limit.as_deref(), Some("$50.00"));
        assert_eq!(spend.remaining_percent, Some(75.0));

        // Exhausted total with noUsageBasedAllowed marks quota_exhausted.
        let exhausted = project_limits(
            &json!({
                "billingCycleEnd": "1796118286000",
                "planUsage": { "totalPercentUsed": 100.0, "autoPercentUsed": 100.0, "apiPercentUsed": 100.0 }
            }),
            None,
            Some(&json!({ "noUsageBasedAllowed": true })),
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

    #[tokio::test]
    async fn expired_jwt_with_refresh_token_reports_temporarily_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let auth_path = dir.path().join("auth.json");
        std::fs::write(
            &auth_path,
            serde_json::to_vec(&json!({
                "accessToken": fake_jwt(1_700_000_000),
                "refreshToken": "refresh-tok"
            }))
            .unwrap(),
        )
        .unwrap();

        let stop = CancellationToken::new();
        let ov = TestOverrides {
            auth_file: Some(auth_path),
            now_ms: Some(1_795_000_000_000),
            file_only: true,
            ..Default::default()
        };
        let res = read_account_limits(&stop, Some(&ov)).await;
        assert_eq!(res.status, "unavailable");
        assert_eq!(res.reason, Some("temporarily_unavailable"));
    }
}
