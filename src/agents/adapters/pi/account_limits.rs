//! Read-only multi-provider account limits for Pi (`~/.pi/agent/auth.json`
//! plus explicit provider environment variables). Never refreshes OAuth tokens
//! and never executes `!`-prefixed credential commands.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use futures::future::join_all;
use reqwest::header::HeaderValue;
use reqwest::{Client, StatusCode};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

use crate::agents::adapters::copilot::account_limits::{
    copilot_user_url, fetch_copilot_bucket, valid_domain, valid_token,
};
use crate::agents::adapters::deepseek;
use crate::agents::adapters::deepseek::client::read_capped;
use crate::agents::domain::account_limits::{
    AccountLimit, AccountLimitWindow, AccountLimits, Credits,
};

const MAX_AUTH_FILE_BYTES: usize = 256 * 1024;
const MAX_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_TOKEN_BYTES: usize = 8192;
const MAX_JWT_PAYLOAD_BYTES: usize = 16 * 1024;
const OPENAI_AUTH_CLAIM: &str = "https://api.openai.com/auth";
const OPENROUTER_KEY_URL: &str = "https://openrouter.ai/api/v1/key";
const OPENAI_CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
pub(super) const CACHE_TTL: Duration = Duration::from_secs(30);
pub(super) type LimitsCache = tokio::sync::Mutex<Option<(Instant, u64, [u8; 32], AccountLimits)>>;

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Default)]
pub(crate) struct TestOverrides {
    pub auth_path: Option<PathBuf>,
    pub deepseek_url: Option<String>,
    pub openrouter_url: Option<String>,
    pub copilot_url: Option<String>,
    pub openai_codex_url: Option<String>,
    pub openai_chatgpt_url: Option<String>,
    pub now_ms: Option<u64>,
    pub env_only: bool,
}

#[derive(Clone)]
struct ResolvedAuth {
    digest: [u8; 32],
    has_unqueried_in_auth_json: bool,
    saw_any_in_auth_json: bool,
    has_any_supported_env: bool,
    queries: Vec<ProviderQuery>,
    skipped_temporarily_unavailable: bool,
}

#[derive(Clone)]
enum ProviderQuery {
    OpenAiOAuth {
        provider_id: &'static str,
        bucket_id: &'static str,
        bucket_name: &'static str,
        url: String,
        access_token: String,
        account_id: Option<String>,
    },
    GithubCopilot {
        url: String,
        token: String,
    },
    Deepseek {
        url: String,
        api_key: String,
    },
    OpenRouter {
        url: String,
        token: String,
    },
}

impl ProviderQuery {
    fn digest_into(&self, hasher: &mut Sha256) {
        match self {
            Self::OpenAiOAuth {
                provider_id,
                url,
                access_token,
                account_id,
                ..
            } => {
                hasher.update(provider_id.as_bytes());
                hasher.update(b"\0");
                hasher.update(url.as_bytes());
                hasher.update(b"\0");
                hasher.update(access_token.as_bytes());
                hasher.update(b"\0");
                hasher.update(account_id.as_deref().unwrap_or_default().as_bytes());
            }
            Self::GithubCopilot { url, token } => {
                hasher.update(b"github-copilot\0");
                hasher.update(url.as_bytes());
                hasher.update(b"\0");
                hasher.update(token.as_bytes());
            }
            Self::Deepseek { url, api_key } => {
                hasher.update(b"deepseek\0");
                hasher.update(url.as_bytes());
                hasher.update(b"\0");
                hasher.update(api_key.as_bytes());
            }
            Self::OpenRouter { url, token } => {
                hasher.update(b"openrouter\0");
                hasher.update(url.as_bytes());
                hasher.update(b"\0");
                hasher.update(token.as_bytes());
            }
        }
        hasher.update(b"\n");
    }
}

fn sanitize_secret(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_TOKEN_BYTES
        || trimmed.starts_with('!')
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    Some(trimmed.to_owned())
}

fn lookup_env(driver_env: &[(String, String)], key: &str, env_only: bool) -> Option<String> {
    if let Some((_, val)) = driver_env.iter().rev().find(|(k, _)| k == key) {
        if !val.trim().is_empty() {
            return Some(val.clone());
        }
    }
    if env_only {
        return None;
    }
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

fn resolve_auth_json_path(
    driver_env: &[(String, String)],
    env_only: bool,
    override_path: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(path) = override_path {
        return Some(path.to_path_buf());
    }
    if let Some(dir) = lookup_env(driver_env, "PI_CODING_AGENT_DIR", env_only) {
        let trimmed = dir.trim();
        let expanded = if trimmed == "~" {
            dirs::home_dir()?
        } else if let Some(rest) = trimmed.strip_prefix("~/") {
            dirs::home_dir()?.join(rest)
        } else {
            PathBuf::from(trimmed)
        };
        return Some(expanded.join("auth.json"));
    }
    dirs::home_dir().map(|h| h.join(".pi").join("agent").join("auth.json"))
}

enum AuthFileState {
    Missing,
    Unreadable,
    Parsed {
        map: Map<String, Value>,
        mtime_nanos: u128,
        len: u64,
    },
}

async fn read_auth_json(path: &Path) -> AuthFileState {
    let file = match super::sessions::open_regular(path).await {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return AuthFileState::Missing,
        Err(_) => return AuthFileState::Unreadable,
    };
    let Ok(meta) = file.metadata().await else {
        return AuthFileState::Unreadable;
    };
    if !meta.is_file() || meta.len() > MAX_AUTH_FILE_BYTES as u64 {
        return AuthFileState::Unreadable;
    }
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let len = meta.len();

    let mut bytes = Vec::new();
    if file
        .take(MAX_AUTH_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .await
        .is_err()
    {
        return AuthFileState::Unreadable;
    }
    if bytes.len() > MAX_AUTH_FILE_BYTES {
        return AuthFileState::Unreadable;
    }
    let Ok(raw_text) = std::str::from_utf8(&bytes) else {
        return AuthFileState::Unreadable;
    };
    let text = raw_text.strip_prefix('\u{feff}').unwrap_or(raw_text);
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(text) else {
        return AuthFileState::Unreadable;
    };
    AuthFileState::Parsed {
        map,
        mtime_nanos,
        len,
    }
}

fn json_u64(v: &Value) -> Option<u64> {
    if let Some(n) = v.as_u64() {
        return Some(n);
    }
    let f = v.as_f64()?;
    (f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f <= (u64::MAX as f64)).then_some(f as u64)
}

fn valid_header_value(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 256 {
        return None;
    }
    HeaderValue::from_str(trimmed).ok()?;
    Some(trimmed.to_owned())
}

fn extract_chatgpt_account_id(cred: &Value, access_token: &str) -> Option<String> {
    if let Some(id) = cred
        .get("accountId")
        .and_then(Value::as_str)
        .and_then(valid_header_value)
    {
        return Some(id);
    }
    let mut parts = access_token.split('.');
    let _header = parts.next()?;
    let payload_b64 = parts.next()?;
    let _sig = parts.next()?;
    if parts.next().is_some() || payload_b64.len() > MAX_JWT_PAYLOAD_BYTES {
        return None;
    }
    let decoded = URL_SAFE_NO_PAD.decode(payload_b64).ok()?;
    let claims: Value = serde_json::from_slice(&decoded).ok()?;
    claims
        .get(OPENAI_AUTH_CLAIM)
        .and_then(|obj| obj.get("chatgpt_account_id"))
        .and_then(Value::as_str)
        .and_then(valid_header_value)
}

fn entry_api_or_oauth(cred: &Value, allow_oauth_access: bool) -> Option<String> {
    let kind = cred.get("type").and_then(Value::as_str)?;
    match kind {
        "api_key" => cred
            .get("key")
            .and_then(Value::as_str)
            .and_then(sanitize_secret),
        "oauth" if allow_oauth_access => cred
            .get("access")
            .and_then(Value::as_str)
            .and_then(sanitize_secret),
        _ => None,
    }
}

fn extract_domain_hint(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.contains("://") {
        let parsed = reqwest::Url::parse(trimmed).ok()?;
        return parsed.host_str().and_then(valid_domain);
    }
    let host = trimmed.split('/').next().unwrap_or(trimmed);
    valid_domain(host)
}

async fn resolve_auth(
    driver_env: &[(String, String)],
    overrides: Option<&TestOverrides>,
) -> ResolvedAuth {
    let env_only = overrides.is_some_and(|o| o.env_only);
    let now_ms = overrides
        .and_then(|o| o.now_ms)
        .unwrap_or_else(crate::tasks::domain::now_ms);
    let auth_path = resolve_auth_json_path(
        driver_env,
        env_only,
        overrides.and_then(|o| o.auth_path.as_deref()),
    );
    let state = match auth_path.as_deref() {
        Some(path) => read_auth_json(path).await,
        None => AuthFileState::Missing,
    };

    let mut hasher = Sha256::new();
    let (map, saw_any_in_auth_json) = match state {
        AuthFileState::Missing => {
            hasher.update(b"missing\0");
            (Map::new(), false)
        }
        AuthFileState::Unreadable => {
            hasher.update(b"unreadable\0");
            (Map::new(), true)
        }
        AuthFileState::Parsed {
            map,
            mtime_nanos,
            len,
        } => {
            hasher.update(b"parsed\0");
            hasher.update(mtime_nanos.to_le_bytes());
            hasher.update(len.to_le_bytes());
            let non_empty = !map.is_empty();
            (map, non_empty)
        }
    };

    let mut queries = Vec::new();
    let mut skipped_temporarily_unavailable = false;
    let mut handled_auth_keys = BTreeMap::<&'static str, bool>::new();

    for (provider_id, bucket_id, bucket_name, url_override) in [
        (
            "openai-codex",
            "pi-openai-codex",
            "OpenAI Codex",
            overrides.and_then(|o| o.openai_codex_url.as_ref()),
        ),
        (
            "openai-chatgpt",
            "pi-openai-chatgpt",
            "OpenAI ChatGPT",
            overrides.and_then(|o| o.openai_chatgpt_url.as_ref()),
        ),
    ] {
        if let Some(cred) = map.get(provider_id) {
            if cred.get("type").and_then(Value::as_str) == Some("oauth") {
                if let Some(access_token) = cred
                    .get("access")
                    .and_then(Value::as_str)
                    .and_then(sanitize_secret)
                {
                    let expired = cred
                        .get("expires")
                        .and_then(json_u64)
                        .is_some_and(|exp| exp <= now_ms.saturating_add(5_000));
                    if expired {
                        skipped_temporarily_unavailable = true;
                        handled_auth_keys.insert(provider_id, true);
                    } else {
                        let account_id = extract_chatgpt_account_id(cred, &access_token);
                        let url = url_override
                            .cloned()
                            .unwrap_or_else(|| OPENAI_CODEX_USAGE_URL.to_owned());
                        queries.push(ProviderQuery::OpenAiOAuth {
                            provider_id,
                            bucket_id,
                            bucket_name,
                            url,
                            access_token,
                            account_id,
                        });
                        handled_auth_keys.insert(provider_id, true);
                    }
                }
            }
        }
    }

    let copilot_offline = lookup_env(driver_env, "COPILOT_OFFLINE", env_only).is_some_and(|v| {
        let t = v.trim();
        t.eq_ignore_ascii_case("true") || t == "1"
    });
    let copilot_env =
        lookup_env(driver_env, "COPILOT_GITHUB_TOKEN", env_only).and_then(|v| valid_token(&v));
    let mut copilot_resolved = None;
    if let Some(cred) = map.get("github-copilot") {
        let kind = cred.get("type").and_then(Value::as_str);
        match kind {
            Some("oauth") => {
                if let Some(token) = cred
                    .get("refresh")
                    .and_then(Value::as_str)
                    .and_then(valid_token)
                    .filter(|t| !t.starts_with('!'))
                {
                    let domain = cred
                        .get("enterpriseUrl")
                        .and_then(Value::as_str)
                        .and_then(extract_domain_hint)
                        .unwrap_or_else(|| "github.com".to_owned());
                    copilot_resolved = Some((domain, token));
                    handled_auth_keys.insert("github-copilot", true);
                }
            }
            Some("api_key") => {
                if let Some(token) = cred
                    .get("key")
                    .and_then(Value::as_str)
                    .and_then(valid_token)
                    .filter(|t| !t.starts_with('!'))
                {
                    copilot_resolved = Some(("github.com".to_owned(), token));
                    handled_auth_keys.insert("github-copilot", true);
                }
            }
            _ => {}
        }
    } else if let Some(token) = copilot_env.clone() {
        copilot_resolved = Some(("github.com".to_owned(), token));
    }
    if let Some((domain, token)) = copilot_resolved {
        if copilot_offline {
            skipped_temporarily_unavailable = true;
        } else if let Some(url) = overrides
            .and_then(|o| o.copilot_url.clone())
            .or_else(|| copilot_user_url(&domain))
        {
            queries.push(ProviderQuery::GithubCopilot { url, token });
        } else {
            skipped_temporarily_unavailable = true;
        }
    }

    let deepseek_env =
        lookup_env(driver_env, "DEEPSEEK_API_KEY", env_only).and_then(|v| sanitize_secret(&v));
    let deepseek_key = if let Some(cred) = map.get("deepseek") {
        let hit = entry_api_or_oauth(cred, false);
        if hit.is_some() {
            handled_auth_keys.insert("deepseek", true);
        }
        hit
    } else {
        deepseek_env.clone()
    };
    if let Some(api_key) = deepseek_key {
        let base_override = lookup_env(driver_env, "DEEPSEEK_BASE_URL", env_only);
        if let Some(url) = overrides
            .and_then(|o| o.deepseek_url.clone())
            .or_else(|| deepseek::auth::resolve_balance_url(base_override.as_deref()))
        {
            queries.push(ProviderQuery::Deepseek { url, api_key });
        } else {
            skipped_temporarily_unavailable = true;
        }
    }

    let openrouter_env =
        lookup_env(driver_env, "OPENROUTER_API_KEY", env_only).and_then(|v| sanitize_secret(&v));
    let openrouter_key = if let Some(cred) = map.get("openrouter") {
        let hit = entry_api_or_oauth(cred, true);
        if hit.is_some() {
            handled_auth_keys.insert("openrouter", true);
        }
        hit
    } else {
        openrouter_env.clone()
    };
    if let Some(token) = openrouter_key {
        let url = overrides
            .and_then(|o| o.openrouter_url.clone())
            .unwrap_or_else(|| OPENROUTER_KEY_URL.to_owned());
        queries.push(ProviderQuery::OpenRouter { url, token });
    }

    let has_unqueried_in_auth_json = map
        .keys()
        .any(|key| !handled_auth_keys.contains_key(key.as_str()));
    let has_any_supported_env =
        copilot_env.is_some() || deepseek_env.is_some() || openrouter_env.is_some();

    for q in &queries {
        q.digest_into(&mut hasher);
    }
    hasher.update([u8::from(skipped_temporarily_unavailable)]);

    ResolvedAuth {
        digest: hasher.finalize().into(),
        has_unqueried_in_auth_json,
        saw_any_in_auth_json,
        has_any_supported_env,
        queries,
        skipped_temporarily_unavailable,
    }
}

fn decimal_string(v: &Value) -> Option<String> {
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() || trimmed.len() > 256 {
            return None;
        }
        let unsigned = trimmed.strip_prefix('-').unwrap_or(trimmed);
        let mut dot = false;
        let mut digits = 0usize;
        for b in unsigned.bytes() {
            if b.is_ascii_digit() {
                digits += 1;
            } else if b == b'.' && !dot {
                dot = true;
            } else {
                return None;
            }
        }
        return (digits > 0).then(|| trimmed.to_owned());
    }
    let f = v.as_f64().filter(|n| n.is_finite())?;
    let formatted = if (f.fract()).abs() < 1e-9 {
        format!("{:.0}", f)
    } else {
        format!("{:.2}", f)
    };
    (formatted.len() <= 256).then_some(formatted)
}

fn map_codex_wham_window(id: &str, v: &Value) -> Option<AccountLimitWindow> {
    let obj = v.as_object()?;
    let used_percent = obj
        .get("used_percent")
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite() && *n >= 0.0)?;
    let remaining = (100.0 - used_percent).clamp(0.0, 100.0);
    let window_duration_minutes = obj
        .get("limit_window_seconds")
        .and_then(json_u64)
        .filter(|secs| *secs >= 60)
        .map(|secs| secs / 60);
    let resets_at_ms = obj
        .get("reset_at")
        .and_then(json_u64)
        .and_then(|secs| secs.checked_mul(1000));
    Some(AccountLimitWindow {
        id: id.to_owned(),
        label: None,
        unit: "percent".to_owned(),
        used: Some(used_percent),
        limit: Some(100.0),
        remaining: Some(remaining),
        window_duration_minutes,
        resets_at_ms,
    })
}

pub(crate) fn map_codex_wham_bucket(
    value: &Value,
    bucket_id: &str,
    bucket_name: &str,
) -> Result<(AccountLimit, Option<bool>), &'static str> {
    let plan_type = value
        .get("plan_type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 64)
        .map(str::to_owned);

    let rate_limit = value.get("rate_limit").and_then(Value::as_object);
    let allowed = rate_limit
        .and_then(|rl| rl.get("allowed"))
        .and_then(Value::as_bool);
    let limit_reached = rate_limit
        .and_then(|rl| rl.get("limit_reached"))
        .and_then(Value::as_bool);

    let mut windows = Vec::new();
    if let Some(rl) = rate_limit {
        for (key, id) in [
            ("primary_window", "primary"),
            ("secondary_window", "secondary"),
        ] {
            if let Some(raw_win) = rl.get(key) {
                if let Some(window) = map_codex_wham_window(id, raw_win) {
                    windows.push(window);
                }
            }
        }
    }

    let credits = value
        .get("credits")
        .and_then(Value::as_object)
        .map(|c| Credits {
            has_credits: c.get("has_credits").and_then(Value::as_bool),
            unlimited: c.get("unlimited").and_then(Value::as_bool),
            balance: c.get("balance").and_then(decimal_string),
            currency: None,
        });

    if windows.is_empty()
        && credits.is_none()
        && plan_type.is_none()
        && allowed.is_none()
        && limit_reached.is_none()
    {
        return Err("temporarily_unavailable");
    }

    Ok((
        AccountLimit {
            id: bucket_id.to_owned(),
            name: Some(bucket_name.to_owned()),
            plan_type,
            model_id: None,
            credits,
            individual_limit: None,
            spend_control_reached: None,
            limit_reached_reason: (limit_reached == Some(true))
                .then(|| "rate_limit_reached".to_owned()),
            windows,
        },
        allowed,
    ))
}

async fn fetch_openai_wham_bucket(
    http: &Client,
    url: &str,
    access_token: &str,
    account_id: Option<&str>,
    bucket_id: &str,
    bucket_name: &str,
) -> Result<(AccountLimit, Option<bool>), &'static str> {
    let mut req = http
        .get(url)
        .bearer_auth(access_token)
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::USER_AGENT, "muqun-gateway");
    if let Some(id) = account_id {
        req = req.header("chatgpt-account-id", id);
    }
    let resp = req.send().await.map_err(|_| "temporarily_unavailable")?;
    let status = resp.status();
    if status == StatusCode::UNAUTHORIZED {
        return Err("not_authenticated");
    }
    if !status.is_success() {
        return Err("temporarily_unavailable");
    }
    let bytes = read_capped(resp, MAX_RESPONSE_BYTES)
        .await
        .map_err(|_| "temporarily_unavailable")?;
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| "temporarily_unavailable")?;
    map_codex_wham_bucket(&value, bucket_id, bucket_name)
}

pub(crate) fn map_openrouter_bucket(
    value: &Value,
) -> Result<(AccountLimit, Option<bool>), &'static str> {
    let data = value
        .get("data")
        .and_then(Value::as_object)
        .ok_or("temporarily_unavailable")?;
    let disabled = data.get("disabled").and_then(Value::as_bool) == Some(true);
    let plan_type = data
        .get("limit_reset")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 32
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        })
        .map(str::to_owned)
        .or_else(|| (data.get("is_free_tier") == Some(&Value::Bool(true))).then(|| "free".into()));

    let limit = data
        .get("limit")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v > 0.0);
    let limit_remaining = data
        .get("limit_remaining")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite());

    let (credits, windows, ordinary_allowed) = match (limit, limit_remaining) {
        (Some(cap), Some(rem)) => {
            let clamped_rem = rem.max(0.0);
            let rem_str = format!("{clamped_rem:.2}");
            let rem_pct = (clamped_rem / cap * 100.0).clamp(0.0, 100.0);
            let used_pct = ((cap - clamped_rem).max(0.0) / cap * 100.0).clamp(0.0, 100.0);
            (
                Some(Credits {
                    has_credits: Some(clamped_rem > 0.0 && !disabled),
                    unlimited: Some(false),
                    balance: Some(rem_str),
                    currency: Some("USD".to_owned()),
                }),
                vec![AccountLimitWindow {
                    id: "openrouter-limit".to_owned(),
                    label: Some("Credit limit".to_owned()),
                    unit: "percent".to_owned(),
                    used: Some(used_pct),
                    limit: Some(100.0),
                    remaining: Some(rem_pct),
                    window_duration_minutes: None,
                    resets_at_ms: None,
                }],
                Some(clamped_rem > 0.0 && !disabled),
            )
        }
        _ => (
            Some(Credits {
                has_credits: Some(!disabled),
                unlimited: None,
                balance: None,
                currency: None,
            }),
            Vec::new(),
            Some(!disabled),
        ),
    };

    Ok((
        AccountLimit {
            id: "pi-openrouter".to_owned(),
            name: Some("OpenRouter".to_owned()),
            plan_type,
            model_id: None,
            credits,
            individual_limit: None,
            spend_control_reached: disabled.then_some(true),
            limit_reached_reason: disabled.then(|| "key_disabled".to_owned()),
            windows,
        },
        ordinary_allowed,
    ))
}

async fn fetch_openrouter_bucket(
    http: &Client,
    url: &str,
    token: &str,
) -> Result<(AccountLimit, Option<bool>), &'static str> {
    let resp = http
        .get(url)
        .bearer_auth(token)
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::USER_AGENT, "muqun-gateway")
        .send()
        .await
        .map_err(|_| "temporarily_unavailable")?;
    let status = resp.status();
    if status == StatusCode::UNAUTHORIZED {
        return Err("not_authenticated");
    }
    if !status.is_success() {
        return Err("temporarily_unavailable");
    }
    let bytes = read_capped(resp, MAX_RESPONSE_BYTES)
        .await
        .map_err(|_| "temporarily_unavailable")?;
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| "temporarily_unavailable")?;
    map_openrouter_bucket(&value)
}

async fn execute_query(
    http: &Client,
    query: ProviderQuery,
) -> Result<(Vec<AccountLimit>, Option<bool>), &'static str> {
    match query {
        ProviderQuery::OpenAiOAuth {
            bucket_id,
            bucket_name,
            url,
            access_token,
            account_id,
            ..
        } => {
            let (bucket, allowed) = fetch_openai_wham_bucket(
                http,
                &url,
                &access_token,
                account_id.as_deref(),
                bucket_id,
                bucket_name,
            )
            .await?;
            Ok((vec![bucket], allowed))
        }
        ProviderQuery::GithubCopilot { url, token } => {
            let (bucket, allowed) = fetch_copilot_bucket(
                http,
                &url,
                &token,
                "pi-github-copilot",
                Some("GitHub Copilot".to_owned()),
            )
            .await?;
            Ok((vec![bucket], allowed))
        }
        ProviderQuery::Deepseek { url, api_key } => {
            let limits = deepseek::account_limits::fetch_balance(http, &url, &api_key).await;
            if limits.status == "available" {
                let buckets = limits
                    .limits
                    .into_iter()
                    .map(|mut b| {
                        b.id = format!("pi-{}", b.id);
                        b.name = match b.credits.as_ref().and_then(|c| c.currency.as_deref()) {
                            Some(c) => Some(format!("DeepSeek ({c})")),
                            None => Some("DeepSeek".to_owned()),
                        };
                        b
                    })
                    .collect();
                Ok((buckets, limits.ordinary_usage_allowed))
            } else {
                Err(limits.reason.unwrap_or("temporarily_unavailable"))
            }
        }
        ProviderQuery::OpenRouter { url, token } => {
            let (bucket, allowed) = fetch_openrouter_bucket(http, &url, &token).await?;
            Ok((vec![bucket], allowed))
        }
    }
}

pub(super) async fn read_account_limits_uncached(
    driver_env: &[(String, String)],
    stop: &CancellationToken,
    overrides: Option<&TestOverrides>,
) -> ([u8; 32], AccountLimits) {
    let resolved = resolve_auth(driver_env, overrides).await;
    let digest = resolved.digest;

    if resolved.queries.is_empty() {
        let reason = if !resolved.saw_any_in_auth_json
            && !resolved.has_any_supported_env
            && !resolved.skipped_temporarily_unavailable
        {
            "not_authenticated"
        } else {
            "temporarily_unavailable"
        };
        return (digest, AccountLimits::unavailable(reason));
    }

    let Ok(http) = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
    else {
        return (
            digest,
            AccountLimits::unavailable("temporarily_unavailable"),
        );
    };

    let queries = resolved.queries;
    let query_count = queries.len();
    let results = tokio::select! {
        _ = stop.cancelled() => return (digest, AccountLimits::unavailable("temporarily_unavailable")),
        results = join_all(queries.into_iter().map(|q| execute_query(&http, q))) => results,
    };

    let mut buckets = Vec::new();
    let mut allowed_flags = Vec::new();
    let mut not_auth_count = 0usize;

    for result in results {
        match result {
            Ok((mut list, allowed)) => {
                buckets.append(&mut list);
                allowed_flags.push(allowed);
            }
            Err("not_authenticated") => not_auth_count += 1,
            Err(_) => {}
        }
    }

    if buckets.is_empty() {
        let all_not_auth = query_count > 0 && not_auth_count == query_count;
        let reason = if all_not_auth
            && !resolved.has_unqueried_in_auth_json
            && !resolved.skipped_temporarily_unavailable
        {
            "not_authenticated"
        } else {
            "temporarily_unavailable"
        };
        return (digest, AccountLimits::unavailable(reason));
    }

    let ordinary_usage_allowed = if allowed_flags.contains(&Some(true)) {
        Some(true)
    } else if !allowed_flags.is_empty() && allowed_flags.iter().all(|a| *a == Some(false)) {
        Some(false)
    } else {
        None
    };

    (
        digest,
        AccountLimits {
            status: "available",
            reason: None,
            observed_at_ms: crate::tasks::domain::now_ms(),
            ordinary_usage_allowed,
            reset_credits: None,
            limits: buckets,
        },
    )
}

pub(super) async fn read_account_limits(
    driver_env: &[(String, String)],
    cache: &LimitsCache,
    epoch: u64,
    stop: &CancellationToken,
    #[cfg(test)] overrides: Option<&TestOverrides>,
) -> AccountLimits {
    #[cfg(not(test))]
    let overrides: Option<&TestOverrides> = None;

    let resolved = resolve_auth(driver_env, overrides).await;
    {
        let guard = cache.lock().await;
        if let Some((at, cached_epoch, cached_digest, snapshot)) = guard.as_ref() {
            if *cached_epoch == epoch
                && *cached_digest == resolved.digest
                && at.elapsed() < CACHE_TTL
            {
                return snapshot.clone();
            }
        }
    }

    let (digest, snapshot) = read_account_limits_uncached(driver_env, stop, overrides).await;
    let mut guard = cache.lock().await;
    *guard = Some((Instant::now(), epoch, digest, snapshot.clone()));
    snapshot
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::adapters::pi::driver::PiDriver;
    use crate::agents::adapters::pi::rpc::PiCommandLine;
    use crate::agents::adapters::pi::sessions::SessionStore;
    use crate::agents::ports::agent::AgentPort as _;
    use axum::{http::HeaderMap, routing::get, Json, Router};
    use serde_json::json;

    fn make_jwt(account_id: &str) -> String {
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
        let payload = URL_SAFE_NO_PAD.encode(
            json!({
                OPENAI_AUTH_CLAIM: {
                    "chatgpt_account_id": account_id
                }
            })
            .to_string()
            .as_bytes(),
        );
        format!("{header}.{payload}.sig")
    }

    #[tokio::test]
    async fn aggregates_multi_provider_auth_json_and_headers_cleanly() {
        let jwt = make_jwt("acct_codex_123");
        let jwt_expected = format!("Bearer {jwt}");
        let app = Router::new()
            .route(
                "/codex-usage",
                get(move |headers: HeaderMap| {
                    let jwt_expected = jwt_expected.clone();
                    async move {
                        assert_eq!(
                            headers.get("authorization").and_then(|v| v.to_str().ok()),
                            Some(jwt_expected.as_str())
                        );
                        assert_eq!(
                            headers
                                .get("chatgpt-account-id")
                                .and_then(|v| v.to_str().ok()),
                            Some("acct_codex_123")
                        );
                        Json(json!({
                            "plan_type": "plus",
                            "rate_limit": {
                                "allowed": true,
                                "limit_reached": false,
                                "primary_window": {
                                    "used_percent": 30,
                                    "limit_window_seconds": 18000,
                                    "reset_at": 1_800_003_600
                                },
                                "secondary_window": {
                                    "used_percent": 15,
                                    "limit_window_seconds": 604800,
                                    "reset_at": 1_800_500_000
                                }
                            },
                            "credits": {
                                "has_credits": false,
                                "unlimited": false,
                                "balance": "0"
                            }
                        }))
                    }
                }),
            )
            .route(
                "/copilot-user",
                get(|headers: HeaderMap| async move {
                    assert_eq!(
                        headers.get("authorization").and_then(|v| v.to_str().ok()),
                        Some("Bearer gho_pi_refresh")
                    );
                    Json(json!({
                        "copilot_plan": "pro",
                        "quota_reset_date_utc": "2026-12-01T00:00:00Z",
                        "quota_snapshots": {
                            "premium_interactions": {
                                "entitlement": 300,
                                "remaining": 270,
                                "unlimited": false,
                                "overage_permitted": false
                            }
                        }
                    }))
                }),
            )
            .route(
                "/deepseek-balance",
                get(|headers: HeaderMap| async move {
                    assert_eq!(
                        headers.get("authorization").and_then(|v| v.to_str().ok()),
                        Some("Bearer sk-ds-pi")
                    );
                    Json(json!({
                        "is_available": true,
                        "balance_infos": [
                            { "currency": "CNY", "total_balance": "18.50" }
                        ]
                    }))
                }),
            )
            .route(
                "/openrouter-key",
                get(|headers: HeaderMap| async move {
                    assert_eq!(
                        headers.get("authorization").and_then(|v| v.to_str().ok()),
                        Some("Bearer sk-or-pi")
                    );
                    Json(json!({
                        "data": {
                            "disabled": false,
                            "limit": 20.0,
                            "limit_remaining": 15.0,
                            "limit_reset": "monthly"
                        }
                    }))
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let dir = crate::test_state_dir().join(format!("pi-limits-multi-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let auth_path = dir.join("auth.json");
        std::fs::write(
            &auth_path,
            serde_json::to_vec(&json!({
                "openai-codex": {
                    "type": "oauth",
                    "access": jwt,
                    "refresh": "rt_unused",
                    "expires": 1_800_050_000_000u64
                },
                "github-copilot": {
                    "type": "oauth",
                    "refresh": "gho_pi_refresh",
                    "access": "short_lived_copilot_token",
                    "expires": 1_700_000_000_000u64
                },
                "deepseek": {
                    "type": "api_key",
                    "key": "sk-ds-pi"
                },
                "openrouter": {
                    "type": "api_key",
                    "key": "sk-or-pi"
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let driver = PiDriver::new(
            PiCommandLine {
                binary: PathBuf::from("unused"),
                extension: PathBuf::from("unused"),
            },
            SessionStore::new(dir.join("sessions")),
            true,
            Duration::from_secs(60),
            vec![],
        );
        driver.set_limits_test_overrides(TestOverrides {
            auth_path: Some(auth_path.clone()),
            deepseek_url: Some(format!("{base}/deepseek-balance")),
            openrouter_url: Some(format!("{base}/openrouter-key")),
            copilot_url: Some(format!("{base}/copilot-user")),
            openai_codex_url: Some(format!("{base}/codex-usage")),
            openai_chatgpt_url: None,
            now_ms: Some(1_800_000_000_000),
            env_only: true,
        });

        let limits = driver.account_limits().await.unwrap();
        assert_eq!(limits.status, "available");
        assert_eq!(limits.ordinary_usage_allowed, Some(true));
        let ids: Vec<&str> = limits.limits.iter().map(|b| b.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "pi-openai-codex",
                "pi-github-copilot",
                "pi-deepseek-cny",
                "pi-openrouter"
            ]
        );

        let ds = &limits.limits[2];
        assert_eq!(ds.name.as_deref(), Some("DeepSeek (CNY)"));
        assert_eq!(
            ds.credits.as_ref().and_then(|c| c.balance.as_deref()),
            Some("18.50")
        );
        assert_eq!(
            ds.credits.as_ref().and_then(|c| c.currency.as_deref()),
            Some("CNY")
        );

        let or_bucket = &limits.limits[3];
        assert_eq!(or_bucket.plan_type.as_deref(), Some("monthly"));
        assert_eq!(
            or_bucket
                .credits
                .as_ref()
                .and_then(|c| c.balance.as_deref()),
            Some("15.00")
        );
        assert_eq!(
            or_bucket
                .credits
                .as_ref()
                .and_then(|c| c.currency.as_deref()),
            Some("USD")
        );
        assert_eq!(or_bucket.windows[0].remaining, Some(75.0));

        assert!(crate::orchestration::is_account_limits_exhausted(&limits, None).is_none());

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn enforces_security_and_auth_diagnostic_boundaries() {
        let dir = crate::test_state_dir().join(format!("pi-limits-edge-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let stop = CancellationToken::new();

        // 1. Missing auth.json and no supported env -> not_authenticated.
        let missing_auth = dir.join("missing.json");
        let ov_missing = TestOverrides {
            auth_path: Some(missing_auth),
            env_only: true,
            now_ms: Some(1_800_000_000_000),
            ..Default::default()
        };
        let (_, missing_res) = read_account_limits_uncached(&[], &stop, Some(&ov_missing)).await;
        assert_eq!(missing_res.status, "unavailable");
        assert_eq!(missing_res.reason, Some("not_authenticated"));

        // 2. Bang (`!`) command key is never executed; anthropic-only returns temporarily_unavailable.
        let marker = dir.join("must-not-exist");
        let bang_auth = dir.join("bang-auth.json");
        std::fs::write(
            &bang_auth,
            serde_json::to_vec(&json!({
                "deepseek": { "type": "api_key", "key": format!("!touch {}", marker.display()) },
                "anthropic": { "type": "api_key", "key": "sk-ant-valid" }
            }))
            .unwrap(),
        )
        .unwrap();
        let ov_bang = TestOverrides {
            auth_path: Some(bang_auth),
            env_only: true,
            now_ms: Some(1_800_000_000_000),
            ..Default::default()
        };
        let (_, bang_res) = read_account_limits_uncached(&[], &stop, Some(&ov_bang)).await;
        assert!(!marker.exists(), "!command in auth.json must never execute");
        assert_eq!(bang_res.status, "unavailable");
        assert_eq!(bang_res.reason, Some("temporarily_unavailable"));

        // 3. Expired OpenAI Codex OAuth token is skipped without refresh.
        let expired_auth = dir.join("expired-auth.json");
        std::fs::write(
            &expired_auth,
            serde_json::to_vec(&json!({
                "openai-codex": {
                    "type": "oauth",
                    "access": make_jwt("acct_exp"),
                    "refresh": "rt_must_not_refresh",
                    "expires": 1_799_000_000_000u64
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let ov_exp = TestOverrides {
            auth_path: Some(expired_auth),
            openai_codex_url: Some("http://127.0.0.1:1/unreachable".into()),
            env_only: true,
            now_ms: Some(1_800_000_000_000),
            ..Default::default()
        };
        let (_, exp_res) = read_account_limits_uncached(&[], &stop, Some(&ov_exp)).await;
        assert_eq!(exp_res.status, "unavailable");
        assert_eq!(exp_res.reason, Some("temporarily_unavailable"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
