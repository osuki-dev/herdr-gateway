//! Read-only GitHub Copilot subscription quota reader using existing host credentials.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use reqwest::{Client, StatusCode};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::agents::adapters::deepseek::client::read_capped;
use crate::agents::adapters::t3::client::ms_from_iso;
use crate::agents::domain::account_limits::{
    AccountLimit, AccountLimitWindow, AccountLimits, Credits,
};

const MAX_CONFIG_BYTES: usize = 256 * 1024;
const MAX_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_CLI_TOKEN_BYTES: usize = 4 * 1024;
const CACHE_TTL: Duration = Duration::from_secs(30);

type CachedSnapshot = (Instant, [u8; 32], AccountLimits);
static CACHE: OnceLock<Mutex<Option<CachedSnapshot>>> = OnceLock::new();

pub(crate) fn is_copilot_offline() -> bool {
    std::env::var("COPILOT_OFFLINE").is_ok_and(|v| {
        let trimmed = v.trim();
        trimmed.eq_ignore_ascii_case("true") || trimmed == "1"
    })
}

pub(crate) fn valid_token(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 512
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    Some(trimmed.to_owned())
}

pub(crate) fn valid_domain(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || trimmed.contains("..")
        || !trimmed.bytes().next()?.is_ascii_alphanumeric()
        || !trimmed.bytes().last()?.is_ascii_alphanumeric()
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
    {
        return None;
    }
    Some(trimmed.to_ascii_lowercase())
}

pub(crate) fn copilot_user_url(domain: &str) -> Option<String> {
    let host = valid_domain(domain)?;
    if host == "github.com" {
        Some("https://api.github.com/copilot_internal/user".to_owned())
    } else {
        Some(format!("https://api.{host}/copilot_internal/user"))
    }
}

pub(crate) fn parse_iso_or_date_ms(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.len() == 10 {
        let bytes = trimmed.as_bytes();
        let is_date = bytes[4] == b'-'
            && bytes[7] == b'-'
            && bytes
                .iter()
                .enumerate()
                .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit());
        if is_date {
            return ms_from_iso(&format!("{trimmed}T00:00:00Z"));
        }
    }
    if let Some(stem) = trimmed
        .strip_suffix("+00:00")
        .or_else(|| trimmed.strip_suffix("-00:00"))
    {
        return ms_from_iso(&format!("{stem}Z"));
    }
    ms_from_iso(trimmed)
}

fn extract_domain_from_key(key: &str) -> String {
    let without_scheme = key.split_once("://").map(|(_, rest)| rest).unwrap_or(key);
    let authority = without_scheme.split('/').next().unwrap_or(without_scheme);
    let host = authority.split(':').next().unwrap_or(authority);
    valid_domain(host).unwrap_or_else(|| "github.com".to_owned())
}

fn read_regular_json(path: &Path) -> Option<Value> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_CONFIG_BYTES as u64 {
        return None;
    }
    let mut buf = Vec::new();
    file.take(MAX_CONFIG_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > MAX_CONFIG_BYTES {
        return None;
    }
    serde_json::from_slice(&strip_json_comments(&buf)).ok()
}

/// Copilot CLI's config is JSON with `//` and `/* */` comments: drop them,
/// leaving strings alone.
fn strip_json_comments(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let (mut i, mut in_string) = (0, false);
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            out.push(b);
            if b == b'\\' && i + 1 < bytes.len() {
                out.push(bytes[i + 1]);
                i += 1;
            } else if b == b'"' {
                in_string = false;
            }
        } else if bytes[i..].starts_with(b"//") {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        } else if bytes[i..].starts_with(b"/*") {
            i += 2;
            while i < bytes.len() && !bytes[i..].starts_with(b"*/") {
                i += 1;
            }
            i += 2;
            continue;
        } else {
            in_string = b == b'"';
            out.push(b);
        }
        i += 1;
    }
    out
}

/// The account Copilot CLI runs as, from its config.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CopilotLogin {
    /// Its token, kept in the config itself.
    Token { domain: String, token: String },
    /// Its token is in the `copilot-cli` keyring under `username`.
    Keyring { domain: String, username: String },
}

/// What the config says Copilot signs in as: the last logged-in user (the
/// CLI's own camelCase keys, or the older snake_case ones) -- never some
/// other account's token. Without one, a single stored token is used.
pub(crate) fn copilot_login(value: &Value) -> Option<CopilotLogin> {
    let field = |camel: &str, snake: &str| value.get(camel).or_else(|| value.get(snake));
    let tokens = field("copilotTokens", "copilot_tokens").and_then(Value::as_object);
    let text = |entry: &Value, key: &str| {
        entry
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let last = field("lastLoggedInUser", "last_logged_in_user")
        .and_then(|last| Some((text(last, "host")?, text(last, "login")?)));
    let Some((host, login)) = last else {
        let mut stored = tokens?
            .iter()
            .filter_map(|(key, token)| Some((key, token.as_str().and_then(valid_token)?)));
        return match (stored.next(), stored.next()) {
            (Some((key, token)), None) => Some(CopilotLogin::Token {
                domain: extract_domain_from_key(key),
                token,
            }),
            _ => None,
        };
    };
    let host = if host.contains("://") {
        host
    } else {
        format!("https://{host}")
    };
    let username = format!("{host}:{login}");
    let bare = username.split_once("://").map(|(_, rest)| rest.to_owned());
    let token = [Some(username.as_str()), bare.as_deref()]
        .into_iter()
        .flatten()
        .find_map(|key| tokens?.get(key)?.as_str().and_then(valid_token));
    let domain = extract_domain_from_key(&username);
    Some(match token {
        Some(token) => CopilotLogin::Token { domain, token },
        None => CopilotLogin::Keyring { domain, username },
    })
}

pub(crate) fn parse_copilot_hosts_token(value: &Value) -> Option<(String, String)> {
    let obj = value.as_object()?;
    for (key, entry) in obj {
        if key == "github.com" || key.starts_with("github.com:") {
            if let Some(token) = entry
                .get("oauth_token")
                .and_then(Value::as_str)
                .and_then(valid_token)
            {
                return Some((extract_domain_from_key(key), token));
            }
        }
    }
    for (key, entry) in obj {
        if let Some(token) = entry
            .get("oauth_token")
            .and_then(Value::as_str)
            .and_then(valid_token)
        {
            return Some((extract_domain_from_key(key), token));
        }
    }
    None
}

fn non_empty_env_path(key: &str) -> Option<PathBuf> {
    let raw = std::env::var(key).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        return dirs::home_dir().map(|home| home.join(rest));
    }
    Some(PathBuf::from(trimmed))
}

async fn read_gh_cli_token(stop: &CancellationToken) -> Option<String> {
    let gh = crate::agents::tasks::find_on_path("gh")?;
    let mut cmd = tokio::process::Command::new(gh);
    cmd.args(["auth", "token", "--hostname", "github.com"])
        .env("GH_PROMPT_DISABLED", "1")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn().ok()?;
    let stdout = child.stdout.take()?;

    let read_fut = async {
        let mut buf = Vec::new();
        let mut limited = stdout.take(MAX_CLI_TOKEN_BYTES as u64 + 1);
        limited.read_to_end(&mut buf).await.ok()?;
        if buf.len() > MAX_CLI_TOKEN_BYTES {
            return None;
        }
        let status = child.wait().await.ok()?;
        if !status.success() {
            return None;
        }
        let text = String::from_utf8(buf).ok()?;
        valid_token(&text)
    };

    tokio::select! {
        _ = stop.cancelled() => None,
        res = tokio::time::timeout(Duration::from_secs(3), read_fut) => res.ok().flatten(),
    }
}

async fn resolve_copilot_credential(stop: &CancellationToken) -> Option<(String, String)> {
    for env_key in ["COPILOT_GITHUB_TOKEN", "GH_TOKEN", "GITHUB_TOKEN"] {
        if let Ok(raw) = std::env::var(env_key) {
            if let Some(token) = valid_token(&raw) {
                return Some(("github.com".to_owned(), token));
            }
        }
    }

    let copilot_cfg = non_empty_env_path("COPILOT_HOME")
        .or_else(|| dirs::home_dir().map(|h| h.join(".copilot")))
        .map(|d| d.join("config.json"));
    // Once the config names the account Copilot runs as, only that
    // account's token will do: another login's limits would be wrong.
    match copilot_cfg.and_then(|path| copilot_login(&read_regular_json(&path)?)) {
        Some(CopilotLogin::Token { domain, token }) => return Some((domain, token)),
        Some(CopilotLogin::Keyring { domain, username }) => {
            #[cfg(unix)]
            let token = crate::agents::adapters::antigravity::account_limits::read_secret_tool(
                "copilot-cli",
                &username,
                stop,
            )
            .await
            .and_then(|bytes| valid_token(std::str::from_utf8(&bytes).ok()?));
            #[cfg(not(unix))]
            let token = {
                let _ = username;
                None
            };
            return token.map(|token| (domain, token));
        }
        None => {}
    }

    let legacy_dir = non_empty_env_path("XDG_CONFIG_HOME")
        .or_else(|| dirs::home_dir().map(|h| h.join(".config")))
        .map(|d| d.join("github-copilot"));
    if let Some(dir) = legacy_dir {
        for file_name in ["hosts.json", "apps.json"] {
            if let Some(json) = read_regular_json(&dir.join(file_name)) {
                if let Some(hit) = parse_copilot_hosts_token(&json) {
                    return Some(hit);
                }
            }
        }
    }

    read_gh_cli_token(stop)
        .await
        .map(|token| ("github.com".to_owned(), token))
}

fn build_snapshot_window(
    id: &str,
    label: &str,
    snap: &Value,
    resets_at_ms: Option<u64>,
) -> Option<AccountLimitWindow> {
    if let (Some(entitlement), Some(remaining)) = (
        snap.get("entitlement")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0),
        snap.get("remaining")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite()),
    ) {
        let clamped_rem = remaining.max(0.0);
        let used = (entitlement - remaining).max(0.0);
        return Some(AccountLimitWindow {
            id: id.to_owned(),
            label: Some(label.to_owned()),
            unit: "requests".to_owned(),
            used: Some(used),
            limit: Some(entitlement),
            remaining: Some(clamped_rem),
            window_duration_minutes: None,
            resets_at_ms,
        });
    }
    if let Some(pct_rem) = snap
        .get("percent_remaining")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
    {
        let rem = pct_rem.clamp(0.0, 100.0);
        let used = (100.0 - rem).clamp(0.0, 100.0);
        return Some(AccountLimitWindow {
            id: id.to_owned(),
            label: Some(label.to_owned()),
            unit: "percent".to_owned(),
            used: Some(used),
            limit: Some(100.0),
            remaining: Some(rem),
            window_duration_minutes: None,
            resets_at_ms,
        });
    }
    None
}

pub(crate) fn map_copilot_bucket(
    value: &Value,
    bucket_id: &str,
    bucket_name: Option<String>,
) -> Result<(AccountLimit, Option<bool>), &'static str> {
    let plan_type = value
        .get("copilot_plan")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 64)
        .map(str::to_owned);

    let resets_at_ms = [
        "quota_reset_date_utc",
        "quota_reset_date",
        "limited_user_reset_date",
    ]
    .into_iter()
    .find_map(|key| {
        value
            .get(key)
            .and_then(Value::as_str)
            .and_then(parse_iso_or_date_ms)
    });

    let mut windows = Vec::new();
    let mut saw_unlimited = false;

    if let Some(snaps) = value.get("quota_snapshots").and_then(Value::as_object) {
        for (key, label) in [
            ("premium_interactions", "Premium requests"),
            ("chat", "Chat"),
            ("completions", "Completions"),
        ] {
            let Some(snap) = snaps.get(key) else {
                continue;
            };
            if snap.get("unlimited").and_then(Value::as_bool) == Some(true) {
                saw_unlimited = true;
                continue;
            }
            if let Some(window) = build_snapshot_window(key, label, snap, resets_at_ms) {
                windows.push(window);
            }
        }
    } else if let (Some(monthly), Some(limited)) = (
        value.get("monthly_quotas").and_then(Value::as_object),
        value.get("limited_user_quotas").and_then(Value::as_object),
    ) {
        for (key, label) in [("chat", "Chat"), ("completions", "Completions")] {
            let Some(limit) = monthly
                .get(key)
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v > 0.0)
            else {
                continue;
            };
            let Some(remaining) = limited
                .get(key)
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite())
            else {
                continue;
            };
            let clamped_rem = remaining.max(0.0);
            let used = (limit - remaining).max(0.0);
            windows.push(AccountLimitWindow {
                id: key.to_owned(),
                label: Some(label.to_owned()),
                unit: "requests".to_owned(),
                used: Some(used),
                limit: Some(limit),
                remaining: Some(clamped_rem),
                window_duration_minutes: None,
                resets_at_ms,
            });
        }
    }

    let mut credits = None;
    let mut ordinary_allowed = None;
    let mut limit_reached_reason = None;

    if windows.is_empty() && saw_unlimited {
        credits = Some(Credits {
            has_credits: Some(true),
            unlimited: Some(true),
            balance: None,
            currency: None,
        });
        ordinary_allowed = Some(true);
    } else if !windows.is_empty() {
        let overage_permitted = value
            .pointer("/quota_snapshots/premium_interactions/overage_permitted")
            .and_then(Value::as_bool);
        if windows
            .iter()
            .all(|w| w.remaining.is_some_and(|r| r <= 0.0))
            && overage_permitted == Some(false)
        {
            ordinary_allowed = Some(false);
            limit_reached_reason = Some("quota_exhausted".to_owned());
        } else if windows.iter().any(|w| w.remaining.is_some_and(|r| r > 0.0)) {
            ordinary_allowed = Some(true);
        }
    }

    if windows.is_empty() && credits.is_none() && plan_type.is_none() {
        return Err("temporarily_unavailable");
    }

    Ok((
        AccountLimit {
            id: bucket_id.to_owned(),
            name: bucket_name,
            plan_type,
            model_id: None,
            credits,
            individual_limit: None,
            spend_control_reached: None,
            limit_reached_reason,
            windows,
        },
        ordinary_allowed,
    ))
}

pub(crate) async fn fetch_copilot_bucket(
    http: &Client,
    url: &str,
    token: &str,
    bucket_id: &str,
    bucket_name: Option<String>,
) -> Result<(AccountLimit, Option<bool>), &'static str> {
    let resp = http
        .get(url)
        .bearer_auth(token)
        .header(reqwest::header::ACCEPT, "application/json")
        .header("X-GitHub-Api-Version", "2022-11-28")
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
    map_copilot_bucket(&value, bucket_id, bucket_name)
}

fn credential_digest(url: &str, token: &str) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(url.as_bytes());
    h.update(b"\0");
    h.update(token.as_bytes());
    h.finalize().into()
}

pub(crate) async fn read_account_limits(stop: &CancellationToken) -> AccountLimits {
    if is_copilot_offline() {
        return AccountLimits::unavailable("temporarily_unavailable");
    }
    let Some((domain, token)) = resolve_copilot_credential(stop).await else {
        return AccountLimits::unavailable("not_authenticated");
    };
    let Some(url) = copilot_user_url(&domain) else {
        return AccountLimits::unavailable("temporarily_unavailable");
    };
    read_account_limits_cached(&url, &token, stop, true).await
}

pub(crate) async fn read_account_limits_for_url(
    url: &str,
    token: &str,
    stop: &CancellationToken,
) -> AccountLimits {
    read_account_limits_cached(url, token, stop, false).await
}

async fn read_account_limits_cached(
    url: &str,
    token: &str,
    stop: &CancellationToken,
    use_cache: bool,
) -> AccountLimits {
    let key = credential_digest(url, token);
    if use_cache {
        let mutex = CACHE.get_or_init(|| Mutex::new(None));
        let guard = mutex.lock().await;
        if let Some((at, cached_key, snapshot)) = guard.as_ref() {
            if *cached_key == key && at.elapsed() < CACHE_TTL {
                return snapshot.clone();
            }
        }
    }

    let Ok(http) = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
    else {
        return AccountLimits::unavailable("temporarily_unavailable");
    };

    let fetch = fetch_copilot_bucket(&http, url, token, "copilot", Some("GitHub Copilot".into()));
    let snapshot = tokio::select! {
        _ = stop.cancelled() => return AccountLimits::unavailable("temporarily_unavailable"),
        res = fetch => match res {
            Ok((bucket, ordinary_usage_allowed)) => AccountLimits {
                status: "available",
                reason: None,
                observed_at_ms: crate::tasks::domain::now_ms(),
                ordinary_usage_allowed,
                reset_credits: None,
                limits: vec![bucket],
            },
            Err(reason) => AccountLimits::unavailable(reason),
        }
    };

    if use_cache {
        let mutex = CACHE.get_or_init(|| Mutex::new(None));
        let mut guard = mutex.lock().await;
        *guard = Some((Instant::now(), key, snapshot.clone()));
    }
    snapshot
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::HeaderMap, routing::get, Json, Router};
    use serde_json::json;

    #[test]
    fn parses_copilot_tokens_and_legacy_hosts_configs() {
        let cfg = json!({
            "last_logged_in_user": {
                "host": "https://ghe.example.com",
                "login": "alice"
            },
            "copilot_tokens": {
                "https://github.com:bob": "gho_bob_token",
                "https://ghe.example.com:alice": "gho_alice_token"
            }
        });
        assert_eq!(
            copilot_login(&cfg),
            Some(CopilotLogin::Token {
                domain: "ghe.example.com".to_owned(),
                token: "gho_alice_token".to_owned()
            })
        );

        let fallback_cfg = json!({
            "copilot_tokens": {
                "https://github.com:bob": "gho_bob_token"
            }
        });
        assert_eq!(
            copilot_login(&fallback_cfg),
            Some(CopilotLogin::Token {
                domain: "github.com".to_owned(),
                token: "gho_bob_token".to_owned()
            })
        );

        let hosts = json!({
            "enterprise.example.com:alice": { "oauth_token": "ghu_ent" },
            "github.com:alice": { "oauth_token": "ghu_public" }
        });
        assert_eq!(
            parse_copilot_hosts_token(&hosts),
            Some(("github.com".to_owned(), "ghu_public".to_owned()))
        );

        assert_eq!(
            copilot_user_url("github.com").as_deref(),
            Some("https://api.github.com/copilot_internal/user")
        );
        assert_eq!(
            copilot_user_url("ghe.example.com").as_deref(),
            Some("https://api.ghe.example.com/copilot_internal/user")
        );
        assert_eq!(copilot_user_url("github.com/evil"), None);
    }

    /// The CLI's real config: comments, camelCase keys, the token in the
    /// keyring. It names the account Copilot runs as, so that account's
    /// keyring entry is the one to read -- not `gh`'s, which may be someone
    /// else.
    #[test]
    fn the_cli_config_names_the_keyring_entry_of_the_account_copilot_uses() {
        let text = br#"// User settings belong in settings.json.
// This file is managed automatically.
{
  "firstLaunchAt": "2026-08-14T10:01:00.000Z",
  "loggedInUsers": [
    { "host": "https://github.com", "login": "alice", "kind": "user" },
    { "host": "https://github.com", "login": "bob", "kind": "user" }
  ],
  "lastLoggedInUser": { "host": "https://github.com", "login": "alice" }
}
"#;
        let config: Value = serde_json::from_slice(&strip_json_comments(text)).unwrap();
        assert_eq!(
            copilot_login(&config),
            Some(CopilotLogin::Keyring {
                domain: "github.com".to_owned(),
                username: "https://github.com:alice".to_owned()
            })
        );
    }

    #[tokio::test]
    async fn fetches_and_maps_copilot_quota_snapshots_exhaustion_and_unauth() {
        let app = Router::new()
            .route(
                "/pro",
                get(|headers: HeaderMap| async move {
                    assert_eq!(
                        headers.get("authorization").and_then(|v| v.to_str().ok()),
                        Some("Bearer gho_valid")
                    );
                    assert_eq!(
                        headers
                            .get("x-github-api-version")
                            .and_then(|v| v.to_str().ok()),
                        Some("2022-11-28")
                    );
                    Json(json!({
                        "copilot_plan": "individual",
                        "quota_reset_date_utc": "2026-12-01T00:00:00.000Z",
                        "quota_snapshots": {
                            "premium_interactions": {
                                "entitlement": 300,
                                "remaining": 240,
                                "percent_remaining": 80.0,
                                "unlimited": false,
                                "overage_permitted": false
                            },
                            "chat": { "unlimited": true },
                            "completions": { "unlimited": true }
                        }
                    }))
                }),
            )
            .route(
                "/exhausted-strict",
                get(|| async {
                    Json(json!({
                        "copilot_plan": "pro",
                        "quota_reset_date": "2026-12-01",
                        "quota_snapshots": {
                            "premium_interactions": {
                                "entitlement": 50,
                                "remaining": 0,
                                "unlimited": false,
                                "overage_permitted": false
                            }
                        }
                    }))
                }),
            )
            .route(
                "/exhausted-overage",
                get(|| async {
                    Json(json!({
                        "copilot_plan": "pro",
                        "quota_reset_date": "2026-12-01",
                        "quota_snapshots": {
                            "premium_interactions": {
                                "entitlement": 50,
                                "remaining": 0,
                                "unlimited": false,
                                "overage_permitted": true
                            }
                        }
                    }))
                }),
            )
            .route(
                "/unlimited",
                get(|| async {
                    Json(json!({
                        "copilot_plan": "enterprise",
                        "quota_snapshots": {
                            "chat": { "unlimited": true },
                            "completions": { "unlimited": true }
                        }
                    }))
                }),
            )
            .route(
                "/unauth",
                get(|| async { (StatusCode::UNAUTHORIZED, Json(json!({"message": "Bad"}))) }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let stop = CancellationToken::new();

        let pro = read_account_limits_for_url(&format!("{base}/pro"), "gho_valid", &stop).await;
        assert_eq!(pro.status, "available");
        assert_eq!(pro.ordinary_usage_allowed, Some(true));
        assert_eq!(pro.limits.len(), 1);
        assert_eq!(pro.limits[0].plan_type.as_deref(), Some("individual"));
        assert_eq!(pro.limits[0].windows.len(), 1);
        let w = &pro.limits[0].windows[0];
        assert_eq!(w.id, "premium_interactions");
        assert_eq!(w.unit, "requests");
        assert_eq!(w.limit, Some(300.0));
        assert_eq!(w.remaining, Some(240.0));
        assert_eq!(w.used, Some(60.0));
        assert_eq!(w.resets_at_ms, ms_from_iso("2026-12-01T00:00:00Z"));
        assert!(crate::orchestration::is_account_limits_exhausted(&pro, None).is_none());

        let strict =
            read_account_limits_for_url(&format!("{base}/exhausted-strict"), "gho_valid", &stop)
                .await;
        assert_eq!(strict.ordinary_usage_allowed, Some(false));
        assert_eq!(
            strict.limits[0].limit_reached_reason.as_deref(),
            Some("quota_exhausted")
        );
        assert_eq!(
            strict.limits[0].windows[0].resets_at_ms,
            ms_from_iso("2026-12-01T00:00:00Z")
        );
        assert!(crate::orchestration::is_account_limits_exhausted(&strict, None).is_some());

        let overage =
            read_account_limits_for_url(&format!("{base}/exhausted-overage"), "gho_valid", &stop)
                .await;
        assert_eq!(overage.ordinary_usage_allowed, None);
        assert_eq!(overage.limits[0].limit_reached_reason, None);

        let unlimited =
            read_account_limits_for_url(&format!("{base}/unlimited"), "gho_valid", &stop).await;
        assert_eq!(unlimited.status, "available");
        assert_eq!(unlimited.ordinary_usage_allowed, Some(true));
        let credits = unlimited.limits[0].credits.as_ref().unwrap();
        assert_eq!(credits.unlimited, Some(true));
        assert_eq!(credits.has_credits, Some(true));

        let unauth =
            read_account_limits_for_url(&format!("{base}/unauth"), "bad_token", &stop).await;
        assert_eq!(unauth.status, "unavailable");
        assert_eq!(unauth.reason, Some("not_authenticated"));

        server.abort();
    }
}
