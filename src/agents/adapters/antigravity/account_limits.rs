//! Read-only Google Antigravity quota, plan tier, and credit reader.
//!
//! Combines live ACP session observations (`_meta.antigravity.tier` and
//! quota-reached reset countdowns) with read-only queries against Antigravity's
//! official quota endpoints (`GET https://aicode.googleapis.com/v1alpha:fetchQuotaStatus`,
//! `POST https://cloudcode-pa.googleapis.com/v1internal:loadCodeAssist`, and
//! enterprise fallback `POST https://cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary`)
//! using the existing host OAuth token stored by `agy`. Never refreshes or
//! rotates tokens, never writes to disk or keyring, and never triggers macOS
//! Keychain modal prompts or browser sign-in flows.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::{Client, StatusCode};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use super::driver::account_limits_at;
use crate::agents::adapters::acp::session::ObservedLimitsStore;
use crate::agents::adapters::deepseek::client::read_capped;
use crate::agents::adapters::t3::client::ms_from_iso;
use crate::agents::domain::account_limits::{
    AccountLimit, AccountLimitWindow, AccountLimits, Credits, ResetCredit, ResetCredits,
};

const MAX_TOKEN_FILE_BYTES: usize = 256 * 1024;
const MAX_CLI_TOKEN_BYTES: usize = 64 * 1024;
const MAX_PROJECT_ID_BYTES: usize = 256;
const MAX_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_GROUPS: usize = 16;
const MAX_WINDOWS_PER_GROUP: usize = 16;
const MAX_RESET_CREDITS: usize = 64;
const JS_MAX_SAFE_INT: u64 = 9_007_199_254_740_991;

const AICODE_QUOTA_URL: &str = "https://aicode.googleapis.com/v1alpha:fetchQuotaStatus";
const CLOUDCODE_LOAD_URL: &str = "https://cloudcode-pa.googleapis.com/v1internal:loadCodeAssist";
const CLOUDCODE_QUOTA_SUMMARY_URL: &str =
    "https://cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary";
const DAILY_CLOUDCODE_QUOTA_URL: &str =
    "https://daily-cloudcode-pa.googleapis.com/v1internal:retrieveUserQuota";
const DAILY_CLOUDCODE_QUOTA_SUMMARY_URL: &str =
    "https://daily-cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary";

const SEVEN_DAYS_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const SLIDING_RESET_TOLERANCE_MS: u64 = 15 * 60 * 1000;

/// Versioned Antigravity User-Agent matching the official language server.
/// Cloud Code Assist gates `Gemini Models` in `retrieveUserQuotaSummary` on a
/// versioned `antigravity/<semver>` User-Agent; bare `"antigravity"` drops the
/// Gemini group and returns only 3P models.
fn antigravity_user_agent() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "antigravity/2.36.0 darwin/arm64",
        ("macos", _) => "antigravity/2.36.0 darwin/amd64",
        ("windows", "aarch64") => "antigravity/2.36.0 windows/arm64",
        ("windows", _) => "antigravity/2.36.0 windows/amd64",
        (_, "aarch64") => "antigravity/2.36.0 linux/arm64",
        _ => "antigravity/2.36.0 linux/amd64",
    }
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Default)]
pub(crate) struct TestOverrides {
    pub app_data_dir: Option<PathBuf>,
    pub token_file: Option<PathBuf>,
    pub aicode_quota_url: Option<String>,
    pub load_code_assist_url: Option<String>,
    pub quota_summary_url: Option<String>,
    pub daily_quota_url: Option<String>,
    pub daily_quota_summary_url: Option<String>,
    pub now_ms: Option<u64>,
    pub file_only: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedCredential {
    pub access_token: String,
    pub has_refresh_token: bool,
    pub project_id: Option<String>,
    /// Which account the login is (`account_key`), never the address.
    pub account: Option<u64>,
}

/// An opaque key of the account a stored login names (its
/// `id_token_email`), to compare logins without keeping the address.
fn account_key(root: &serde_json::Map<String, Value>) -> Option<u64> {
    use std::hash::{Hash as _, Hasher as _};
    let email = root
        .get("id_token_email")
        .or_else(|| root.get("token")?.get("id_token_email"))?
        .as_str()?
        .trim()
        .to_ascii_lowercase();
    if email.is_empty() {
        return None;
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    email.hash(&mut hasher);
    Some(hasher.finish())
}

/// The account `agy` signs in as when started now: the login it reads at
/// start, resolved as for limits.
pub(crate) async fn signed_in_account(stop: &CancellationToken) -> Option<u64> {
    match resolve_credential(
        &TestOverrides::default(),
        crate::tasks::domain::now_ms(),
        stop,
    )
    .await
    {
        CredentialState::Ready(credential) => credential.account,
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub(crate) enum CredentialState {
    Ready(ResolvedCredential),
    Expired { has_refresh_token: bool },
    Missing,
}

fn bounded_str(v: &Value, max_chars: usize) -> Option<String> {
    let trimmed = v.as_str()?.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(max_chars).collect())
}

pub(crate) fn valid_access_token(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 4096
        || trimmed.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    Some(trimmed.to_owned())
}

fn valid_project_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'.'))
    {
        return None;
    }
    Some(trimmed.to_owned())
}

fn is_valid_decimal(raw: &str) -> bool {
    if raw.is_empty() || raw.len() > 256 {
        return false;
    }
    let unsigned = raw.strip_prefix('-').unwrap_or(raw);
    let mut dot = false;
    let mut digits = 0usize;
    for byte in unsigned.bytes() {
        if byte.is_ascii_digit() {
            digits += 1;
        } else if byte == b'.' && !dot {
            dot = true;
        } else {
            return false;
        }
    }
    digits > 0
}

fn positive_decimal(raw: &str) -> bool {
    !raw.starts_with('-') && raw.bytes().any(|b| matches!(b, b'1'..=b'9'))
}

fn decimal_from_value(v: &Value) -> Option<String> {
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if is_valid_decimal(trimmed) {
            return Some(trimmed.to_owned());
        }
        return None;
    }
    if let Some(u) = v.as_u64() {
        return Some(u.to_string());
    }
    if let Some(i) = v.as_i64() {
        return Some(i.to_string());
    }
    None
}

/// Parse RFC 3339 timestamps (`YYYY-MM-DDTHH:MM:SS[.fffffffff](Z|+HH:MM|-HH:MM)`)
/// into Unix epoch milliseconds.
pub(crate) fn parse_rfc3339_ms(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.len() < 20 || trimmed.len() > 64 {
        return None;
    }
    let (stem, offset_sign, offset_ms): (&str, i8, u64) = if let Some(s) = trimmed
        .strip_suffix('Z')
        .or_else(|| trimmed.strip_suffix('z'))
    {
        (s, 0, 0)
    } else if trimmed.len() > 6 {
        let split_at = trimmed.len() - 6;
        if !trimmed.is_char_boundary(split_at) {
            return None;
        }
        let (s, tz) = trimmed.split_at(split_at);
        let tz_bytes = tz.as_bytes();
        let sign = match tz_bytes[0] {
            b'+' => 1i8,
            b'-' => -1i8,
            _ => return None,
        };
        if tz_bytes[3] != b':' {
            return None;
        }
        let hh: u64 = tz[1..3].parse().ok()?;
        let mm: u64 = tz[4..6].parse().ok()?;
        if hh > 23 || mm > 59 {
            return None;
        }
        (s, sign, (hh * 3600 + mm * 60) * 1000)
    } else {
        return None;
    };

    let (date, time) = stem.split_once('T').or_else(|| stem.split_once('t'))?;
    if let Some((hms, frac)) = time.split_once('.') {
        if hms.is_empty() || frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let normalized = format!("{date}T{hms}.{}Z", &frac[..frac.len().min(3)]);
        let local_ms = ms_from_iso(&normalized)?;
        apply_tz_offset(local_ms, offset_sign, offset_ms)
    } else {
        let normalized = format!("{date}T{time}Z");
        let local_ms = ms_from_iso(&normalized)?;
        apply_tz_offset(local_ms, offset_sign, offset_ms)
    }
}

fn apply_tz_offset(local_ms: u64, sign: i8, offset_ms: u64) -> Option<u64> {
    let utc_ms = match sign {
        0 => local_ms,
        1 => local_ms.checked_sub(offset_ms)?,
        -1 => local_ms.checked_add(offset_ms)?,
        _ => return None,
    };
    (utc_ms <= 8_640_000_000_000_000).then_some(utc_ms)
}

fn read_regular_bytes(path: &Path, max_bytes: usize) -> Option<Vec<u8>> {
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
    Some(buf)
}

fn read_regular_json(path: &Path, max_bytes: usize) -> Option<Value> {
    let bytes = read_regular_bytes(path, max_bytes)?;
    serde_json::from_slice(&bytes).ok()
}

fn resolve_app_data_dir(overrides: &TestOverrides) -> Option<PathBuf> {
    if let Some(dir) = &overrides.app_data_dir {
        return Some(dir.clone());
    }
    if let Ok(raw) = std::env::var("AGY_APP_DATA_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    dirs::home_dir().map(|h| h.join(".gemini").join("antigravity-cli"))
}

fn default_project_id(app_data_dir: Option<&Path>) -> Option<String> {
    let path = app_data_dir?.join("cache").join("default_project_id.txt");
    let bytes = read_regular_bytes(&path, MAX_PROJECT_ID_BYTES)?;
    let text = String::from_utf8(bytes).ok()?;
    valid_project_id(&text)
}

pub(crate) fn parse_stored_token(
    value: &Value,
    fallback_project: Option<String>,
    now_ms: u64,
) -> CredentialState {
    let Some(root) = value.as_object() else {
        return CredentialState::Missing;
    };
    let tok_obj = root.get("token").and_then(Value::as_object).unwrap_or(root);

    let access_token = tok_obj
        .get("access_token")
        .or_else(|| root.get("access_token"))
        .and_then(Value::as_str)
        .and_then(valid_access_token);
    let has_refresh_token = tok_obj
        .get("refresh_token")
        .or_else(|| root.get("refresh_token"))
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

    if let Some(expiry_raw) = tok_obj
        .get("expiry")
        .or_else(|| root.get("expiry"))
        .and_then(Value::as_str)
    {
        if let Some(expiry_ms) = parse_rfc3339_ms(expiry_raw) {
            if expiry_ms <= now_ms {
                return CredentialState::Expired { has_refresh_token };
            }
        }
    }

    let project_id = root
        .get("project_id")
        .or_else(|| root.get("projectId"))
        .and_then(Value::as_str)
        .and_then(valid_project_id)
        .or(fallback_project);

    CredentialState::Ready(ResolvedCredential {
        access_token,
        has_refresh_token,
        project_id,
        account: account_key(root),
    })
}

#[cfg(unix)]
fn verified_user_dbus_env() -> Option<(String, String)> {
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};

    // SAFETY: `geteuid` has no preconditions and reads process credentials only.
    let euid = unsafe { libc::geteuid() };
    let runtime_dir = PathBuf::from(format!("/run/user/{euid}"));
    let bus_socket = runtime_dir.join("bus");
    let meta = std::fs::symlink_metadata(&bus_socket).ok()?;
    if !meta.file_type().is_socket() || meta.uid() != euid {
        return None;
    }
    Some((
        format!("unix:path={}", bus_socket.display()),
        runtime_dir.to_string_lossy().into_owned(),
    ))
}

#[cfg(unix)]
async fn read_secret_tool_json(
    service: &str,
    username: &str,
    stop: &CancellationToken,
) -> Option<Value> {
    serde_json::from_slice(&read_secret_tool(service, username, stop).await?).ok()
}

/// One secret from the user's keyring (`secret-tool lookup`), bounded.
#[cfg(unix)]
pub(crate) async fn read_secret_tool(
    service: &str,
    username: &str,
    stop: &CancellationToken,
) -> Option<Vec<u8>> {
    read_secret_tool_attr(service, "username", username, stop).await
}

/// One secret from the user's keyring (`secret-tool lookup service <s> <attr_key> <attr_val>`), bounded.
#[cfg(unix)]
pub(crate) async fn read_secret_tool_attr(
    service: &str,
    attr_key: &str,
    attr_val: &str,
    stop: &CancellationToken,
) -> Option<Vec<u8>> {
    use std::process::Stdio;
    use tokio::io::AsyncReadExt as _;

    let bin = crate::agents::tasks::find_on_path("secret-tool")?;
    let mut cmd = tokio::process::Command::new(bin);
    cmd.args(["lookup", "service", service, attr_key, attr_val])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true);

    let has_dbus = std::env::var("DBUS_SESSION_BUS_ADDRESS")
        .ok()
        .is_some_and(|v| !v.trim().is_empty());
    if !has_dbus {
        if let Some((dbus_addr, runtime_dir)) = verified_user_dbus_env() {
            cmd.env("DBUS_SESSION_BUS_ADDRESS", dbus_addr);
            let has_xdg = std::env::var("XDG_RUNTIME_DIR")
                .ok()
                .is_some_and(|v| !v.trim().is_empty());
            if !has_xdg {
                cmd.env("XDG_RUNTIME_DIR", runtime_dir);
            }
        }
    }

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
        Some(buf)
    };

    tokio::select! {
        _ = stop.cancelled() => None,
        res = tokio::time::timeout(Duration::from_secs(3), read_fut) => res.ok().flatten(),
    }
}

pub(crate) async fn resolve_credential(
    overrides: &TestOverrides,
    now_ms: u64,
    stop: &CancellationToken,
) -> CredentialState {
    let app_data_dir = resolve_app_data_dir(overrides);
    let fallback_project = default_project_id(app_data_dir.as_deref());

    if let Some(token_file) = &overrides.token_file {
        return match read_regular_json(token_file, MAX_TOKEN_FILE_BYTES) {
            Some(val) => parse_stored_token(&val, fallback_project, now_ms),
            None => CredentialState::Missing,
        };
    }

    let mut candidate_files = Vec::new();
    if let Some(dir) = &app_data_dir {
        candidate_files.push(dir.join("keyring").join("antigravity-oauth-token"));
        candidate_files.push(dir.join("antigravity-oauth-token"));
    }
    if !overrides.file_only {
        if let Some(home) = dirs::home_dir() {
            candidate_files.push(home.join(".gemini").join("jetski-standalone-oauth-token"));
        }
    }

    let mut saw_expired_refresh = false;
    for path in candidate_files {
        if let Some(val) = read_regular_json(&path, MAX_TOKEN_FILE_BYTES) {
            match parse_stored_token(&val, fallback_project.clone(), now_ms) {
                CredentialState::Ready(cred) => return CredentialState::Ready(cred),
                CredentialState::Expired {
                    has_refresh_token: true,
                } => saw_expired_refresh = true,
                CredentialState::Expired {
                    has_refresh_token: false,
                }
                | CredentialState::Missing => {}
            }
        }
    }

    #[cfg(unix)]
    if !overrides.file_only {
        for (service, username) in [
            ("gemini", "antigravity"),
            ("antigravity-oauth-token", "gemini"),
        ] {
            if let Some(val) = read_secret_tool_json(service, username, stop).await {
                match parse_stored_token(&val, fallback_project.clone(), now_ms) {
                    CredentialState::Ready(cred) => return CredentialState::Ready(cred),
                    CredentialState::Expired { has_refresh_token } => {
                        return CredentialState::Expired { has_refresh_token };
                    }
                    CredentialState::Missing => {}
                }
            }
        }
    }

    #[cfg(not(unix))]
    let _ = stop;

    if saw_expired_refresh {
        CredentialState::Expired {
            has_refresh_token: true,
        }
    } else {
        CredentialState::Missing
    }
}

enum FetchOutcome {
    Json(Value),
    Unauthorized,
    Unavailable,
}

async fn fetch_get_json(http: &Client, url: &str, token: &str) -> FetchOutcome {
    let resp = match http
        .get(url)
        .bearer_auth(token)
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::USER_AGENT, antigravity_user_agent())
        .send()
        .await
    {
        Ok(r) => r,
        Err(_) => return FetchOutcome::Unavailable,
    };
    decode_response(resp).await
}

async fn fetch_post_json(http: &Client, url: &str, token: &str, body: &Value) -> FetchOutcome {
    let resp = match http
        .post(url)
        .bearer_auth(token)
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .header(reqwest::header::USER_AGENT, antigravity_user_agent())
        .json(body)
        .send()
        .await
    {
        Ok(r) => r,
        Err(_) => return FetchOutcome::Unavailable,
    };
    decode_response(resp).await
}

async fn decode_response(resp: reqwest::Response) -> FetchOutcome {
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

fn extract_plan_tier(load_code_assist: Option<&Value>, live_tier: Option<&str>) -> Option<String> {
    if let Some(lca) = load_code_assist {
        if let Some(paid) = lca.get("paidTier").and_then(Value::as_object) {
            if let Some(name) = paid.get("name").and_then(|v| bounded_str(v, 256)) {
                return Some(name);
            }
            if let Some(id) = paid.get("id").and_then(|v| bounded_str(v, 256)) {
                return Some(id);
            }
        }
        if let Some(live) = live_tier.filter(|s| !s.is_empty()) {
            return Some(live.to_owned());
        }
        if let Some(curr) = lca.get("currentTier").and_then(Value::as_object) {
            let curr_id = curr.get("id").and_then(|v| bounded_str(v, 256));
            let curr_name = curr.get("name").and_then(|v| bounded_str(v, 256));
            if curr_name.as_deref() != Some("Antigravity") && curr_name.is_some() {
                return curr_name;
            }
            if curr_id.is_some() {
                return curr_id;
            }
        }
    }
    live_tier.filter(|s| !s.is_empty()).map(str::to_owned)
}

fn extract_project_from_load(lca: &Value) -> Option<String> {
    let proj = lca.get("cloudaicompanionProject")?;
    if let Some(s) = proj.as_str() {
        return valid_project_id(s);
    }
    proj.get("id")
        .and_then(Value::as_str)
        .and_then(valid_project_id)
}

fn parse_credits_array(arr: &[Value]) -> Option<Credits> {
    let preferred = arr
        .iter()
        .find(|item| item.get("creditType").and_then(Value::as_str) == Some("GOOGLE_ONE_AI"))
        .or_else(|| arr.first())?;
    let amount = preferred.get("creditAmount").and_then(decimal_from_value)?;
    Some(Credits {
        has_credits: Some(positive_decimal(&amount)),
        unlimited: Some(false),
        balance: Some(amount),
        currency: None,
    })
}

fn extract_credits(aicode: Option<&Value>, load_code_assist: Option<&Value>) -> Option<Credits> {
    if let Some(arr) = aicode
        .and_then(|v| v.get("availableCredits"))
        .and_then(Value::as_array)
    {
        if let Some(c) = parse_credits_array(arr) {
            return Some(c);
        }
    }
    if let Some(lca) = load_code_assist {
        for tier_key in ["paidTier", "currentTier"] {
            if let Some(arr) = lca
                .get(tier_key)
                .and_then(|t| t.get("availableCredits"))
                .and_then(Value::as_array)
            {
                if let Some(c) = parse_credits_array(arr) {
                    return Some(c);
                }
            }
        }
    }
    None
}

fn extract_reset_credits(quota_summary: &Value) -> Option<ResetCredits> {
    let banked = quota_summary.get("bankedResets")?.as_array()?;
    if banked.is_empty() {
        return None;
    }
    let mut available_total: u64 = 0;
    let mut rows = Vec::new();
    for item in banked.iter().take(MAX_RESET_CREDITS) {
        let claimable = item.get("claimable").and_then(Value::as_bool);
        let rem_count = item
            .get("remainingCount")
            .and_then(Value::as_u64)
            .unwrap_or(u64::from(claimable == Some(true)));
        if claimable != Some(false) {
            available_total = available_total.saturating_add(rem_count);
        }
        rows.push(ResetCredit {
            status: claimable.map(|c| {
                if c {
                    "available".to_owned()
                } else {
                    "ineligible".to_owned()
                }
            }),
            reset_type: item.get("resetId").and_then(|v| bounded_str(v, 256)),
            expires_at_ms: item
                .get("expireTime")
                .and_then(Value::as_str)
                .and_then(parse_rfc3339_ms),
            title: item.get("displayLabel").and_then(|v| bounded_str(v, 256)),
        });
    }
    Some(ResetCredits {
        available_count: (available_total <= JS_MAX_SAFE_INT).then_some(available_total),
        credits: Some(rows),
    })
}

fn window_order_rank(w: &AccountLimitWindow) -> u8 {
    match w.window_duration_minutes {
        Some(300) => 0,
        Some(10_080) => 1,
        Some(_) => 2,
        None => 3,
    }
}

fn map_summary_bucket_window(bucket: &Value, index: usize) -> Option<AccountLimitWindow> {
    if bucket.get("disabled").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let id = bucket
        .get("bucketId")
        .and_then(|v| bounded_str(v, 128))
        .unwrap_or_else(|| format!("window-{}", index + 1));

    let raw_win = bucket
        .get("refreshWindowLabel")
        .or_else(|| bucket.get("window"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let display_name = bucket.get("displayName").and_then(|v| bounded_str(v, 256));

    let (window_duration_minutes, label) = if raw_win.eq_ignore_ascii_case("5h") {
        (Some(300), None)
    } else if raw_win.eq_ignore_ascii_case("weekly")
        || raw_win.eq_ignore_ascii_case("7d")
        || raw_win.eq_ignore_ascii_case("1w")
    {
        (Some(10_080), None)
    } else if !raw_win.is_empty() {
        (
            None,
            display_name.or_else(|| Some(raw_win.chars().take(256).collect())),
        )
    } else {
        (None, display_name)
    };

    let resets_at_ms = bucket
        .get("resetTime")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339_ms);

    if let Some(frac) = bucket
        .get("remainingFraction")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0)
    {
        let remaining = (frac * 100.0).clamp(0.0, 100.0);
        let used = (100.0 - remaining).clamp(0.0, 100.0);
        return Some(AccountLimitWindow {
            id,
            label,
            unit: "percent".into(),
            used: Some(used),
            limit: Some(100.0),
            remaining: Some(remaining),
            window_duration_minutes,
            resets_at_ms,
        });
    }

    if let Some(rem_amount) = bucket
        .get("remainingAmount")
        .and_then(|v| {
            v.as_f64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
        })
        .filter(|v| v.is_finite() && *v >= 0.0)
    {
        return Some(AccountLimitWindow {
            id,
            label,
            unit: "requests".into(),
            used: None,
            limit: None,
            remaining: Some(rem_amount),
            window_duration_minutes,
            resets_at_ms,
        });
    }

    None
}

fn classify_group_bucket_id(
    display_name: Option<&str>,
    raw_buckets: &[Value],
    index: usize,
) -> String {
    let lower_name = display_name.unwrap_or("").to_ascii_lowercase();
    let has_gemini_id = raw_buckets.iter().any(|b| {
        b.get("bucketId")
            .and_then(Value::as_str)
            .is_some_and(|id| id.to_ascii_lowercase().starts_with("gemini"))
    });
    if has_gemini_id || lower_name.contains("gemini") {
        return "antigravity-gemini".into();
    }
    let has_3p_id = raw_buckets.iter().any(|b| {
        b.get("bucketId")
            .and_then(Value::as_str)
            .is_some_and(|id| id.to_ascii_lowercase().starts_with("3p"))
    });
    if has_3p_id || lower_name.contains("claude") || lower_name.contains("gpt") {
        return "antigravity-3p".into();
    }
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in lower_name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch);
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
        if slug.len() >= 48 {
            break;
        }
    }
    let slug = slug.trim_matches('-');
    if slug.is_empty() {
        format!("antigravity-group-{}", index + 1)
    } else {
        format!("antigravity-{slug}")
    }
}

fn windows_exhausted(windows: &[AccountLimitWindow]) -> bool {
    !windows.is_empty()
        && windows.iter().any(|w| {
            w.remaining.is_some_and(|r| r <= 0.0)
                || (w.unit == "percent" && w.used.is_some_and(|u| u >= 99.5))
        })
}

fn map_quota_summary_groups(
    quota_summary: &Value,
    plan_type: &Option<String>,
    credits: &Option<Credits>,
) -> Vec<AccountLimit> {
    let mut out = Vec::new();
    let mut seen_ids = std::collections::HashSet::new();

    if let Some(groups) = quota_summary.get("groups").and_then(Value::as_array) {
        for (gi, group) in groups.iter().take(MAX_GROUPS).enumerate() {
            let Some(raw_buckets) = group.get("buckets").and_then(Value::as_array) else {
                continue;
            };
            let mut windows: Vec<AccountLimitWindow> = raw_buckets
                .iter()
                .take(MAX_WINDOWS_PER_GROUP)
                .enumerate()
                .filter_map(|(wi, b)| map_summary_bucket_window(b, wi))
                .collect();
            if windows.is_empty() {
                continue;
            }
            windows.sort_by_key(window_order_rank);

            let name = group.get("displayName").and_then(|v| bounded_str(v, 256));
            let base_id = classify_group_bucket_id(name.as_deref(), raw_buckets, gi);
            let id = if seen_ids.insert(base_id.clone()) {
                base_id
            } else {
                let dedup = format!("{base_id}-{}", gi + 1);
                seen_ids.insert(dedup.clone());
                dedup
            };
            let is_first = out.is_empty();
            let exhausted = windows_exhausted(&windows);
            out.push(AccountLimit {
                id,
                name,
                plan_type: if is_first { plan_type.clone() } else { None },
                model_id: None,
                credits: if is_first { credits.clone() } else { None },
                individual_limit: None,
                spend_control_reached: None,
                limit_reached_reason: exhausted.then(|| "quota_exhausted".into()),
                windows,
            });
        }
    }

    if !out.is_empty() {
        return out;
    }

    if let Some(raw_buckets) = quota_summary.get("buckets").and_then(Value::as_array) {
        let mut windows: Vec<AccountLimitWindow> = raw_buckets
            .iter()
            .take(MAX_WINDOWS_PER_GROUP)
            .enumerate()
            .filter_map(|(wi, b)| map_summary_bucket_window(b, wi))
            .collect();
        if !windows.is_empty() {
            windows.sort_by_key(window_order_rank);
            let exhausted = windows_exhausted(&windows);
            out.push(AccountLimit {
                id: "antigravity".into(),
                name: None,
                plan_type: plan_type.clone(),
                model_id: None,
                credits: credits.clone(),
                individual_limit: None,
                spend_control_reached: None,
                limit_reached_reason: exhausted.then(|| "quota_exhausted".into()),
                windows,
            });
        }
    }

    out
}

type GroupQuotaSummary = (Option<(f64, Option<u64>)>, Option<(f64, Option<u64>)>);

fn aggregate_model_buckets(payload: &Value) -> GroupQuotaSummary {
    let Some(buckets) = payload.get("buckets").and_then(Value::as_array) else {
        return (None, None);
    };
    let mut gemini_min: Option<(f64, Option<u64>)> = None;
    let mut third_party_min: Option<(f64, Option<u64>)> = None;

    for b in buckets.iter().take(64) {
        let Some(frac) = b
            .get("remainingFraction")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v >= 0.0)
        else {
            continue;
        };
        let model_id = b
            .pointer("/model/modelId")
            .or_else(|| b.get("modelId"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        if model_id.is_empty() || model_id.starts_with("chat_") || model_id.starts_with("tab_") {
            continue;
        }
        let reset = b
            .get("resetTime")
            .and_then(Value::as_str)
            .and_then(parse_rfc3339_ms);
        let slot = if model_id.starts_with("gemini") {
            &mut gemini_min
        } else if model_id.starts_with("claude") || model_id.starts_with("gpt") {
            &mut third_party_min
        } else {
            continue;
        };
        match slot {
            None => *slot = Some((frac, reset)),
            Some((cur_frac, cur_reset)) => {
                if frac < *cur_frac {
                    *cur_frac = frac;
                    *cur_reset = reset.or(*cur_reset);
                } else if cur_reset.is_none() {
                    *cur_reset = reset;
                }
            }
        }
    }

    (gemini_min, third_party_min)
}

fn map_model_buckets_fallback(
    payload: &Value,
    plan_type: &Option<String>,
    credits: &Option<Credits>,
) -> Vec<AccountLimit> {
    let (gemini_min, third_party_min) = aggregate_model_buckets(payload);

    let mut out = Vec::new();
    for (id, name, entry) in [
        ("antigravity-gemini", "Gemini Models", gemini_min),
        ("antigravity-3p", "Claude and GPT models", third_party_min),
    ] {
        let Some((frac, resets_at_ms)) = entry else {
            continue;
        };
        let remaining = (frac * 100.0).clamp(0.0, 100.0);
        let used = (100.0 - remaining).clamp(0.0, 100.0);
        let is_first = out.is_empty();
        let windows = vec![AccountLimitWindow {
            id: format!("{id}-quota"),
            label: None,
            unit: "percent".into(),
            used: Some(used),
            limit: Some(100.0),
            remaining: Some(remaining),
            window_duration_minutes: Some(300),
            resets_at_ms,
        }];
        let exhausted = windows_exhausted(&windows);
        out.push(AccountLimit {
            id: id.into(),
            name: Some(name.into()),
            plan_type: if is_first { plan_type.clone() } else { None },
            model_id: None,
            credits: if is_first { credits.clone() } else { None },
            individual_limit: None,
            spend_control_reached: None,
            limit_reached_reason: exhausted.then(|| "quota_exhausted".into()),
            windows,
        });
    }
    out
}

fn is_sliding_untouched_weekly(win: &AccountLimitWindow, now_ms: u64) -> bool {
    if win.window_duration_minutes != Some(10_080) || win.remaining.unwrap_or(0.0) < 99.99 {
        return false;
    }
    let Some(resets_at_ms) = win.resets_at_ms else {
        return false;
    };
    let expected = now_ms.saturating_add(SEVEN_DAYS_MS);
    resets_at_ms.abs_diff(expected) <= SLIDING_RESET_TOLERANCE_MS
}

/// Merge grouped 5-hour and weekly summary windows from
/// `daily-cloudcode-pa` (`v1internal:retrieveUserQuotaSummary`) into projected
/// limits whenever daily reports strictly higher consumption than prod `aicode`
/// (or supplies windows/groups missing from prod). Returns the set of group IDs
/// for which `daily_summary` provided an explicit weekly window.
fn merge_daily_quota_summary(
    limits: &mut Vec<AccountLimit>,
    daily_summary: &Value,
    plan_type: &Option<String>,
    credits: &Option<Credits>,
) -> std::collections::HashSet<String> {
    let mut daily_weekly_groups = std::collections::HashSet::new();
    let daily_groups = map_quota_summary_groups(daily_summary, &None, &None);
    for mut dg in daily_groups {
        if dg
            .windows
            .iter()
            .any(|w| w.window_duration_minutes == Some(10_080))
        {
            daily_weekly_groups.insert(dg.id.clone());
        }
        if let Some(group) = limits.iter_mut().find(|l| l.id == dg.id) {
            for dw in dg.windows {
                let matching = group.windows.iter_mut().find(|ew| {
                    match (ew.window_duration_minutes, dw.window_duration_minutes) {
                        (Some(a), Some(b)) => a == b,
                        _ => ew.id == dw.id,
                    }
                });
                if let Some(ew) = matching {
                    if let Some(daily_rem) = dw.remaining {
                        let existing = ew.remaining.unwrap_or(100.0);
                        if daily_rem + 0.01 < existing {
                            ew.remaining = Some(daily_rem);
                            ew.used = dw.used;
                            if dw.resets_at_ms.is_some() {
                                ew.resets_at_ms = dw.resets_at_ms;
                            }
                        }
                    }
                } else {
                    group.windows.push(dw);
                    group.windows.sort_by_key(window_order_rank);
                }
            }
            if windows_exhausted(&group.windows) {
                group.limit_reached_reason = Some("quota_exhausted".into());
            }
        } else {
            if limits.is_empty() {
                dg.plan_type = plan_type.clone();
                dg.credits = credits.clone();
            }
            limits.push(dg);
        }
    }
    daily_weekly_groups
}

/// Merge live 5-hour model-bucket consumption from `daily-cloudcode-pa` into
/// projected limits when it reports strictly higher consumption than the prod
/// `aicode` summary (for example when `agy` runs against `daily-cloudcode-pa`
/// while prod `aicode` stays at an untouched 100%).
fn merge_daily_model_buckets(
    limits: &mut [AccountLimit],
    daily_quota: &Value,
    daily_weekly_groups: &std::collections::HashSet<String>,
    now_ms: u64,
) {
    let (gemini_min, third_party_min) = aggregate_model_buckets(daily_quota);
    for (group_id, entry) in [
        ("antigravity-gemini", gemini_min),
        ("antigravity-3p", third_party_min),
    ] {
        let Some((frac, resets_at_ms)) = entry else {
            continue;
        };
        let remaining = (frac * 100.0).clamp(0.0, 100.0);
        let used = (100.0 - remaining).clamp(0.0, 100.0);
        let Some(group) = limits.iter_mut().find(|l| l.id == group_id) else {
            continue;
        };
        let mut overrode_untouched_prod_5h = false;
        if let Some(win) = group
            .windows
            .iter_mut()
            .find(|w| w.window_duration_minutes == Some(300))
        {
            let existing = win.remaining.unwrap_or(100.0);
            if remaining + 0.01 < existing {
                if existing >= 99.99 {
                    overrode_untouched_prod_5h = true;
                }
                win.remaining = Some(remaining);
                win.used = Some(used);
                if resets_at_ms.is_some() {
                    win.resets_at_ms = resets_at_ms;
                }
            }
        } else if remaining < 99.99 {
            overrode_untouched_prod_5h = true;
            group.windows.push(AccountLimitWindow {
                id: format!("{group_id}-5h"),
                label: None,
                unit: "percent".into(),
                used: Some(used),
                limit: Some(100.0),
                remaining: Some(remaining),
                window_duration_minutes: Some(300),
                resets_at_ms,
            });
            group.windows.sort_by_key(window_order_rank);
        }
        // When prod `aicode` reported an untouched 100% 5h bucket while
        // `daily-cloudcode-pa` reports active 5h consumption, any remaining
        // untouched 100% weekly bucket with a sliding `now + 7d` reset comes
        // from untouched prod rather than daily — drop that stale placeholder
        // unless `daily_summary` confirmed a weekly bucket for this group.
        if overrode_untouched_prod_5h && !daily_weekly_groups.contains(group_id) {
            group
                .windows
                .retain(|w| !is_sliding_untouched_weekly(w, now_ms));
        }
        if windows_exhausted(&group.windows) {
            group.limit_reached_reason = Some("quota_exhausted".into());
        }
    }
}

fn live_store_state(store: &ObservedLimitsStore, now_ms: u64) -> (Option<String>, Option<u64>) {
    store.read(|state| {
        let Some(root) = state.as_object() else {
            return (None, None);
        };
        let tier = root
            .get("tier")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 256)
            .map(str::to_owned);
        let active_reset = root
            .get("exhausted_resets_at_ms")
            .and_then(Value::as_u64)
            .filter(|at| *at > now_ms);
        (tier, active_reset)
    })
}

pub(crate) fn project_remote_limits(
    aicode: Option<&Value>,
    load_code_assist: Option<&Value>,
    cloudcode_summary: Option<&Value>,
    daily_quota: Option<&Value>,
    daily_summary: Option<&Value>,
    store: &ObservedLimitsStore,
    now_ms: u64,
) -> Option<AccountLimits> {
    let (live_tier, active_reset) = live_store_state(store, now_ms);
    let plan_type = extract_plan_tier(load_code_assist, live_tier.as_deref());
    let credits = extract_credits(aicode, load_code_assist);

    let quota_summary = aicode
        .and_then(|v| v.get("quotaSummary"))
        .filter(|v| v.is_object())
        .or(cloudcode_summary);

    let reset_credits = quota_summary
        .and_then(extract_reset_credits)
        .or_else(|| daily_summary.and_then(extract_reset_credits));

    let mut limits = quota_summary
        .map(|qs| map_quota_summary_groups(qs, &plan_type, &credits))
        .unwrap_or_default();

    let mut daily_weekly_groups = std::collections::HashSet::new();
    if let Some(ds) = daily_summary {
        if limits.is_empty() {
            limits = map_quota_summary_groups(ds, &plan_type, &credits);
            for g in &limits {
                if g.windows
                    .iter()
                    .any(|w| w.window_duration_minutes == Some(10_080))
                {
                    daily_weekly_groups.insert(g.id.clone());
                }
            }
        } else {
            daily_weekly_groups = merge_daily_quota_summary(&mut limits, ds, &plan_type, &credits);
        }
    }

    if limits.is_empty() {
        if let Some(ai) = aicode {
            limits = map_model_buckets_fallback(ai, &plan_type, &credits);
        }
    }

    if let Some(daily) = daily_quota {
        if limits.is_empty() {
            limits = map_model_buckets_fallback(daily, &plan_type, &credits);
        } else {
            merge_daily_model_buckets(&mut limits, daily, &daily_weekly_groups, now_ms);
        }
    }

    if limits.is_empty() && credits.is_some() {
        limits.push(AccountLimit {
            id: "antigravity".into(),
            name: None,
            plan_type: plan_type.clone(),
            model_id: None,
            credits,
            individual_limit: None,
            spend_control_reached: None,
            limit_reached_reason: active_reset.map(|_| "individual_quota_reached".into()),
            windows: active_reset
                .into_iter()
                .map(|at| AccountLimitWindow {
                    id: "quota".into(),
                    label: None,
                    unit: "percent".into(),
                    used: Some(100.0),
                    limit: Some(100.0),
                    remaining: Some(0.0),
                    window_duration_minutes: None,
                    resets_at_ms: Some(at),
                })
                .collect(),
        });
    }

    if limits.is_empty() {
        return None;
    }

    let all_buckets_exhausted = !limits.is_empty()
        && limits
            .iter()
            .all(|b| b.limit_reached_reason.is_some() || windows_exhausted(&b.windows));
    let any_window_present = limits.iter().any(|b| !b.windows.is_empty());

    let ordinary_usage_allowed = if all_buckets_exhausted
        || (active_reset.is_some() && limits.len() == 1)
    {
        if limits.len() == 1 && limits[0].limit_reached_reason.is_none() && active_reset.is_some() {
            limits[0].limit_reached_reason = Some("individual_quota_reached".into());
        }
        Some(false)
    } else if any_window_present {
        Some(true)
    } else {
        None
    };

    Some(AccountLimits {
        status: "available",
        reason: None,
        observed_at_ms: now_ms,
        ordinary_usage_allowed,
        reset_credits,
        limits,
    })
}

pub(crate) async fn read_account_limits(
    store: &ObservedLimitsStore,
    signin_failure: Option<u64>,
    stop: &CancellationToken,
    overrides: Option<&TestOverrides>,
) -> AccountLimits {
    let default_overrides = TestOverrides::default();
    let ov = overrides.unwrap_or(&default_overrides);
    let now_ms = ov.now_ms.unwrap_or_else(crate::tasks::domain::now_ms);

    if signin_failure.is_some() {
        return AccountLimits::unavailable("not_authenticated");
    }

    let cred = match resolve_credential(ov, now_ms, stop).await {
        CredentialState::Ready(c) => {
            // Children started as another account retire once idle.
            if let Some(account) = c.account {
                store.record_account(account);
            }
            c
        }
        CredentialState::Expired { has_refresh_token } => {
            let live = account_limits_at(store, None, now_ms);
            if live.status == "available" {
                return live;
            }
            return AccountLimits::unavailable(if has_refresh_token {
                "temporarily_unavailable"
            } else {
                "not_authenticated"
            });
        }
        CredentialState::Missing => {
            return account_limits_at(store, None, now_ms);
        }
    };

    let Ok(http) = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
    else {
        return account_limits_at(store, None, now_ms);
    };

    let aicode_url = ov.aicode_quota_url.as_deref().unwrap_or(AICODE_QUOTA_URL);
    let load_url = ov
        .load_code_assist_url
        .as_deref()
        .unwrap_or(CLOUDCODE_LOAD_URL);
    let summary_url = ov
        .quota_summary_url
        .as_deref()
        .unwrap_or(CLOUDCODE_QUOTA_SUMMARY_URL);
    let has_custom_endpoints = ov.aicode_quota_url.is_some()
        || ov.load_code_assist_url.is_some()
        || ov.quota_summary_url.is_some()
        || ov.daily_quota_url.is_some()
        || ov.daily_quota_summary_url.is_some();
    let daily_quota_url = match ov.daily_quota_url.as_deref() {
        Some(url) => Some(url),
        None if has_custom_endpoints => None,
        None => Some(DAILY_CLOUDCODE_QUOTA_URL),
    };
    let daily_quota_summary_url = match ov.daily_quota_summary_url.as_deref() {
        Some(url) => Some(url),
        None if has_custom_endpoints => None,
        None => Some(DAILY_CLOUDCODE_QUOTA_SUMMARY_URL),
    };

    let load_body = json!({ "metadata": { "ideType": "ANTIGRAVITY" } });
    let daily_body = match cred.project_id.as_deref() {
        Some(p) => json!({ "project": p }),
        None => json!({}),
    };
    let fetch_all = async {
        tokio::join!(
            fetch_get_json(&http, aicode_url, &cred.access_token),
            fetch_post_json(&http, load_url, &cred.access_token, &load_body),
            async {
                match daily_quota_url {
                    Some(url) => fetch_post_json(&http, url, &cred.access_token, &daily_body).await,
                    None => FetchOutcome::Unavailable,
                }
            },
        )
    };

    let (aicode_out, load_out, daily_out) = tokio::select! {
        _ = stop.cancelled() => return AccountLimits::unavailable("temporarily_unavailable"),
        triple = fetch_all => triple,
    };

    let aicode_unauth = matches!(aicode_out, FetchOutcome::Unauthorized);
    let load_unauth = matches!(load_out, FetchOutcome::Unauthorized);
    if aicode_unauth && load_unauth {
        let live = account_limits_at(store, None, now_ms);
        if live.status == "available" {
            return live;
        }
        return AccountLimits::unavailable(if cred.has_refresh_token {
            "temporarily_unavailable"
        } else {
            "not_authenticated"
        });
    }

    let aicode_val = match aicode_out {
        FetchOutcome::Json(v) => Some(v),
        _ => None,
    };
    let load_val = match load_out {
        FetchOutcome::Json(v) => Some(v),
        _ => None,
    };
    let daily_val = match daily_out {
        FetchOutcome::Json(v) => Some(v),
        _ => None,
    };

    let has_aicode_summary = aicode_val
        .as_ref()
        .and_then(|v| v.get("quotaSummary"))
        .and_then(Value::as_object)
        .is_some_and(|qs| {
            qs.get("groups")
                .and_then(Value::as_array)
                .is_some_and(|g| !g.is_empty())
                || qs
                    .get("buckets")
                    .and_then(Value::as_array)
                    .is_some_and(|b| !b.is_empty())
        });

    let resolved_project = load_val
        .as_ref()
        .and_then(extract_project_from_load)
        .or_else(|| cred.project_id.clone());
    let summary_body = match resolved_project {
        Some(p) => json!({ "project": p }),
        None => json!({}),
    };

    let fetch_summaries = async {
        tokio::join!(
            async {
                if !has_aicode_summary {
                    fetch_post_json(&http, summary_url, &cred.access_token, &summary_body).await
                } else {
                    FetchOutcome::Unavailable
                }
            },
            async {
                match daily_quota_summary_url {
                    Some(url) => {
                        fetch_post_json(&http, url, &cred.access_token, &summary_body).await
                    }
                    None => FetchOutcome::Unavailable,
                }
            },
        )
    };
    let (cloudcode_summary_out, daily_summary_out) = tokio::select! {
        _ = stop.cancelled() => (FetchOutcome::Unavailable, FetchOutcome::Unavailable),
        pair = fetch_summaries => pair,
    };
    let cloudcode_summary_val = match cloudcode_summary_out {
        FetchOutcome::Json(v) => Some(v),
        _ => None,
    };
    let daily_summary_val = match daily_summary_out {
        FetchOutcome::Json(v) => Some(v),
        _ => None,
    };

    if let Some(projected) = project_remote_limits(
        aicode_val.as_ref(),
        load_val.as_ref(),
        cloudcode_summary_val.as_ref(),
        daily_val.as_ref(),
        daily_summary_val.as_ref(),
        store,
        now_ms,
    ) {
        return projected;
    }

    account_limits_at(store, None, now_ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        http::HeaderMap,
        routing::{get, post},
        Json, Router,
    };

    #[test]
    fn rfc3339_parser_handles_utc_nanos_and_signed_offsets() {
        assert_eq!(
            parse_rfc3339_ms("2026-11-28T15:31:05Z"),
            ms_from_iso("2026-11-28T15:31:05Z")
        );
        // 23:31:05.911047729+08:00 == 15:31:05.911Z
        assert_eq!(
            parse_rfc3339_ms("2026-11-28T23:31:05.911047729+08:00"),
            ms_from_iso("2026-11-28T15:31:05.911Z")
        );
        // 10:31:05.5-05:00 == 15:31:05.500Z
        assert_eq!(
            parse_rfc3339_ms("2026-11-28T10:31:05.5-05:00"),
            ms_from_iso("2026-11-28T15:31:05.500Z")
        );
        assert_eq!(parse_rfc3339_ms("2026-11-28T15:31:05.abcZ"), None);
        assert_eq!(parse_rfc3339_ms("not-a-timestamp"), None);
    }

    #[tokio::test]
    async fn fetches_aicode_groups_plan_tier_credits_and_banked_resets() {
        let dir = tempfile::tempdir().unwrap();
        let token_path = dir.path().join("antigravity-oauth-token");
        std::fs::write(
            &token_path,
            serde_json::to_vec(&json!({
                "auth_method": "consumer",
                "token": {
                    "access_token": "ya29.test-valid-token",
                    "refresh_token": "1//test-refresh",
                    "expiry": "2026-11-28T23:31:05.911047729+08:00",
                    "token_type": "Bearer"
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let app = Router::new()
            .route(
                "/v1alpha:fetchQuotaStatus",
                get(|headers: HeaderMap| async move {
                    assert_eq!(
                        headers.get("authorization").and_then(|v| v.to_str().ok()),
                        Some("Bearer ya29.test-valid-token")
                    );
                    Json(json!({
                        "availableCredits": [
                            {
                                "creditType": "GOOGLE_ONE_AI",
                                "creditAmount": "1250",
                                "minimumUsableCreditAmount": "10"
                            }
                        ],
                        "quotaSummary": {
                            "groups": [
                                {
                                    "displayName": "Gemini Models",
                                    "buckets": [
                                        {
                                            "bucketId": "gemini-weekly",
                                            "displayName": "Weekly Limit Remaining",
                                            "refreshWindowLabel": "weekly",
                                            "remainingFraction": 0.84,
                                            "resetTime": "2026-12-05T07:45:12Z"
                                        },
                                        {
                                            "bucketId": "gemini-5h",
                                            "displayName": "Five Hour Limit Remaining",
                                            "refreshWindowLabel": "5h",
                                            "remainingFraction": 0.75,
                                            "resetTime": "2026-11-28T17:45:12Z"
                                        }
                                    ]
                                },
                                {
                                    "displayName": "Claude and GPT models",
                                    "buckets": [
                                        {
                                            "bucketId": "3p-weekly",
                                            "displayName": "Weekly Limit Remaining",
                                            "refreshWindowLabel": "weekly",
                                            "remainingFraction": 1.0,
                                            "resetTime": "2026-12-05T15:02:31Z"
                                        },
                                        {
                                            "bucketId": "3p-5h",
                                            "displayName": "Five Hour Limit Remaining",
                                            "refreshWindowLabel": "5h",
                                            "remainingFraction": 1.0,
                                            "resetTime": "2026-11-28T20:02:31Z"
                                        }
                                    ]
                                }
                            ],
                            "bankedResets": [
                                {
                                    "resetId": "reset-1",
                                    "displayLabel": "Quota reset pass",
                                    "expireTime": "2026-12-31T00:00:00Z",
                                    "claimable": true,
                                    "remainingCount": 2
                                }
                            ]
                        }
                    }))
                }),
            )
            .route(
                "/v1internal:loadCodeAssist",
                post(|| async {
                    Json(json!({
                        "currentTier": { "id": "free-tier", "name": "Antigravity" },
                        "paidTier": { "id": "g1-ultra-lite-tier", "name": "Google AI Ultra" },
                        "cloudaicompanionProject": "demo-proj-123"
                    }))
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let now_ms = ms_from_iso("2026-11-28T15:00:00Z").unwrap();
        let store = ObservedLimitsStore::default();
        let stop = CancellationToken::new();
        let ov = TestOverrides {
            token_file: Some(token_path),
            aicode_quota_url: Some(format!("{base}/v1alpha:fetchQuotaStatus")),
            load_code_assist_url: Some(format!("{base}/v1internal:loadCodeAssist")),
            quota_summary_url: Some(format!("{base}/v1internal:retrieveUserQuotaSummary")),
            now_ms: Some(now_ms),
            file_only: true,
            ..Default::default()
        };

        let limits = read_account_limits(&store, None, &stop, Some(&ov)).await;
        assert_eq!(limits.status, "available");
        assert_eq!(limits.ordinary_usage_allowed, Some(true));
        assert_eq!(
            limits
                .reset_credits
                .as_ref()
                .and_then(|r| r.available_count),
            Some(2)
        );
        assert_eq!(limits.limits.len(), 2);

        let gemini = &limits.limits[0];
        assert_eq!(gemini.id, "antigravity-gemini");
        assert_eq!(gemini.name.as_deref(), Some("Gemini Models"));
        assert_eq!(gemini.plan_type.as_deref(), Some("Google AI Ultra"));
        assert_eq!(
            gemini.credits.as_ref().and_then(|c| c.balance.as_deref()),
            Some("1250")
        );
        // Ordered 5h (300m) first, weekly (10_080m) second.
        assert_eq!(gemini.windows.len(), 2);
        assert_eq!(gemini.windows[0].id, "gemini-5h");
        assert_eq!(gemini.windows[0].window_duration_minutes, Some(300));
        assert_eq!(gemini.windows[0].remaining, Some(75.0));
        assert_eq!(gemini.windows[0].used, Some(25.0));
        assert_eq!(gemini.windows[1].id, "gemini-weekly");
        assert_eq!(gemini.windows[1].window_duration_minutes, Some(10_080));
        assert_eq!(gemini.windows[1].remaining, Some(84.0));

        let claude = &limits.limits[1];
        assert_eq!(claude.id, "antigravity-3p");
        assert_eq!(claude.name.as_deref(), Some("Claude and GPT models"));
        assert_eq!(claude.plan_type, None);
        assert!(claude.credits.is_none());
        assert_eq!(claude.windows[0].window_duration_minutes, Some(300));
        assert_eq!(claude.windows[0].remaining, Some(100.0));
        assert!(crate::orchestration::is_account_limits_exhausted(&limits, None).is_none());

        server.abort();
    }

    #[tokio::test]
    async fn falls_back_to_cloudcode_quota_summary_and_handles_expired_tokens_safely() {
        let dir = tempfile::tempdir().unwrap();
        let valid_tok = dir.path().join("valid.json");
        std::fs::write(
            &valid_tok,
            serde_json::to_vec(&json!({
                "access_token": "ya29.enterprise-tok",
                "refresh_token": "1//refresh",
                "expiry": "2026-11-28T16:00:00Z"
            }))
            .unwrap(),
        )
        .unwrap();

        let expired_with_refresh = dir.path().join("expired_refresh.json");
        std::fs::write(
            &expired_with_refresh,
            serde_json::to_vec(&json!({
                "access_token": "ya29.old",
                "refresh_token": "1//refresh",
                "expiry": "2026-11-28T14:00:00Z"
            }))
            .unwrap(),
        )
        .unwrap();

        let expired_no_refresh = dir.path().join("expired_norefresh.json");
        std::fs::write(
            &expired_no_refresh,
            serde_json::to_vec(&json!({
                "access_token": "ya29.old",
                "expiry": "2026-11-28T14:00:00Z"
            }))
            .unwrap(),
        )
        .unwrap();

        let app = Router::new()
            .route(
                "/v1alpha:fetchQuotaStatus",
                get(|| async { (StatusCode::FORBIDDEN, Json(json!({"error": "disabled"}))) }),
            )
            .route(
                "/v1internal:loadCodeAssist",
                post(|| async {
                    Json(json!({
                        "currentTier": { "id": "standard-tier", "name": "Gemini Code Assist Standard" },
                        "cloudaicompanionProject": { "id": "corp-proj-42" }
                    }))
                }),
            )
            .route(
                "/v1internal:retrieveUserQuotaSummary",
                post(|Json(body): Json<Value>| async move {
                    assert_eq!(body["project"], "corp-proj-42");
                    Json(json!({
                        "buckets": [
                            {
                                "bucketId": "corp-5h",
                                "window": "5h",
                                "remainingFraction": 0.5,
                                "resetTime": "2026-11-28T18:00:00Z"
                            }
                        ]
                    }))
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let now_ms = ms_from_iso("2026-11-28T15:00:00Z").unwrap();
        let store = ObservedLimitsStore::default();
        let stop = CancellationToken::new();

        let ok = read_account_limits(
            &store,
            None,
            &stop,
            Some(&TestOverrides {
                token_file: Some(valid_tok),
                aicode_quota_url: Some(format!("{base}/v1alpha:fetchQuotaStatus")),
                load_code_assist_url: Some(format!("{base}/v1internal:loadCodeAssist")),
                quota_summary_url: Some(format!("{base}/v1internal:retrieveUserQuotaSummary")),
                now_ms: Some(now_ms),
                file_only: true,
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(ok.status, "available");
        assert_eq!(ok.limits.len(), 1);
        assert_eq!(
            ok.limits[0].plan_type.as_deref(),
            Some("Gemini Code Assist Standard")
        );
        assert_eq!(ok.limits[0].windows[0].remaining, Some(50.0));

        // Expired access token with a valid refresh token is temporarily_unavailable (never false sign-out).
        let temp = read_account_limits(
            &store,
            None,
            &stop,
            Some(&TestOverrides {
                token_file: Some(expired_with_refresh),
                now_ms: Some(now_ms),
                file_only: true,
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(temp.status, "unavailable");
        assert_eq!(temp.reason, Some("temporarily_unavailable"));

        // Expired access token without any refresh token reports not_authenticated.
        let unauth = read_account_limits(
            &store,
            None,
            &stop,
            Some(&TestOverrides {
                token_file: Some(expired_no_refresh),
                now_ms: Some(now_ms),
                file_only: true,
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(unauth.status, "unavailable");
        assert_eq!(unauth.reason, Some("not_authenticated"));

        server.abort();
    }

    #[tokio::test]
    async fn merges_daily_cloudcode_consumption_over_untouched_prod_aicode_and_preserves_lower_prod(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let token_path = dir.path().join("antigravity-oauth-token");
        std::fs::write(
            &token_path,
            serde_json::to_vec(&json!({
                "token": {
                    "access_token": "ya29.daily-test-token",
                    "refresh_token": "1//refresh",
                    "expiry": "2026-11-30T20:00:00Z"
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let app = Router::new()
            .route(
                "/v1alpha:fetchQuotaStatus",
                get(|| async {
                    Json(json!({
                        "quotaSummary": {
                            "groups": [
                                {
                                    "displayName": "Gemini Models",
                                    "buckets": [
                                        {
                                            "bucketId": "gemini-weekly",
                                            "refreshWindowLabel": "weekly",
                                            "remainingFraction": 1.0,
                                            "resetTime": "2026-12-07T09:15:00Z"
                                        },
                                        {
                                            "bucketId": "gemini-5h",
                                            "refreshWindowLabel": "5h",
                                            "remainingFraction": 1.0,
                                            "resetTime": "2026-11-30T14:15:00Z"
                                        }
                                    ]
                                },
                                {
                                    "displayName": "Claude and GPT models",
                                    "buckets": [
                                        {
                                            "bucketId": "3p-5h",
                                            "refreshWindowLabel": "5h",
                                            "remainingFraction": 1.0
                                        }
                                    ]
                                }
                            ]
                        }
                    }))
                }),
            )
            .route(
                "/v1internal:loadCodeAssist",
                post(|| async {
                    Json(json!({
                        "paidTier": { "id": "g1-ultra-lite-tier", "name": "Google AI Ultra" },
                        "cloudaicompanionProject": "aicode-consumers"
                    }))
                }),
            )
            .route(
                "/daily:retrieveUserQuota",
                post(|| async {
                    Json(json!({
                        "buckets": [
                            {
                                "modelId": "gemini-4-hydrogen-sonar",
                                "remainingFraction": 0.8927,
                                "resetTime": "2026-11-30T11:41:15Z"
                            },
                            {
                                "modelId": "claude-opus-5-5-high",
                                "remainingFraction": 1.0,
                                "resetTime": "2026-11-30T14:15:00Z"
                            }
                        ]
                    }))
                }),
            )
            .route(
                "/aicode-prod-consumed",
                get(|| async {
                    Json(json!({
                        "quotaSummary": {
                            "groups": [
                                {
                                    "displayName": "Gemini Models",
                                    "buckets": [
                                        {
                                            "bucketId": "gemini-5h",
                                            "refreshWindowLabel": "5h",
                                            "remainingFraction": 0.72,
                                            "resetTime": "2026-11-30T12:00:00Z"
                                        }
                                    ]
                                }
                            ]
                        }
                    }))
                }),
            )
            .route(
                "/aicode-forbidden",
                get(|| async { (StatusCode::FORBIDDEN, Json(json!({}))) }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let now_ms = ms_from_iso("2026-11-30T09:15:00Z").unwrap();
        let store = ObservedLimitsStore::default();
        let stop = CancellationToken::new();

        // 1. Untouched prod aicode (100%) gets real daily-cloudcode-pa Gemini 5h consumption (89.27%).
        let merged = read_account_limits(
            &store,
            None,
            &stop,
            Some(&TestOverrides {
                token_file: Some(token_path.clone()),
                aicode_quota_url: Some(format!("{base}/v1alpha:fetchQuotaStatus")),
                load_code_assist_url: Some(format!("{base}/v1internal:loadCodeAssist")),
                daily_quota_url: Some(format!("{base}/daily:retrieveUserQuota")),
                now_ms: Some(now_ms),
                file_only: true,
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(merged.status, "available");
        let gemini = &merged.limits[0];
        assert_eq!(gemini.id, "antigravity-gemini");
        assert!((gemini.windows[0].remaining.unwrap() - 89.27).abs() < 0.01);
        assert!((gemini.windows[0].used.unwrap() - 10.73).abs() < 0.01);
        assert_eq!(
            gemini.windows[0].resets_at_ms,
            ms_from_iso("2026-11-30T11:41:15Z")
        );
        // Untouched 3P bucket stays at 100% without adopting daily's sliding resetTime.
        let claude = &merged.limits[1];
        assert_eq!(claude.id, "antigravity-3p");
        assert_eq!(claude.windows[0].remaining, Some(100.0));
        assert_eq!(claude.windows[0].resets_at_ms, None);

        // 2. When prod aicode already reports lower remaining (72% < 89.27%), prod value wins.
        let prod_wins = read_account_limits(
            &store,
            None,
            &stop,
            Some(&TestOverrides {
                token_file: Some(token_path.clone()),
                aicode_quota_url: Some(format!("{base}/aicode-prod-consumed")),
                load_code_assist_url: Some(format!("{base}/v1internal:loadCodeAssist")),
                daily_quota_url: Some(format!("{base}/daily:retrieveUserQuota")),
                now_ms: Some(now_ms),
                file_only: true,
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(prod_wins.limits[0].windows[0].remaining, Some(72.0));
        assert_eq!(
            prod_wins.limits[0].windows[0].resets_at_ms,
            ms_from_iso("2026-11-30T12:00:00Z")
        );

        // 3. When aicode is unavailable, daily-cloudcode-pa alone still projects model groups.
        let daily_only = read_account_limits(
            &store,
            None,
            &stop,
            Some(&TestOverrides {
                token_file: Some(token_path),
                aicode_quota_url: Some(format!("{base}/aicode-forbidden")),
                load_code_assist_url: Some(format!("{base}/v1internal:loadCodeAssist")),
                quota_summary_url: Some(format!("{base}/aicode-forbidden")),
                daily_quota_url: Some(format!("{base}/daily:retrieveUserQuota")),
                now_ms: Some(now_ms),
                file_only: true,
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(daily_only.status, "available");
        assert_eq!(daily_only.limits.len(), 2);
        assert_eq!(daily_only.limits[0].id, "antigravity-gemini");
        assert!((daily_only.limits[0].windows[0].remaining.unwrap() - 89.27).abs() < 0.01);

        server.abort();
    }

    #[tokio::test]
    async fn merges_daily_quota_summary_weekly_and_5h_over_untouched_prod_aicode() {
        let dir = tempfile::tempdir().unwrap();
        let token_path = dir.path().join("antigravity-oauth-token");
        std::fs::write(
            &token_path,
            serde_json::to_vec(&json!({
                "token": {
                    "access_token": "ya29.daily-weekly-token",
                    "refresh_token": "1//refresh",
                    "expiry": "2026-12-02T20:00:00Z"
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let app = Router::new()
            .route(
                "/v1alpha:fetchQuotaStatus",
                get(|headers: HeaderMap| async move {
                    let ua = headers
                        .get("user-agent")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    assert!(
                        ua.starts_with("antigravity/"),
                        "expected versioned antigravity User-Agent, got {ua:?}"
                    );
                    Json(json!({
                        "quotaSummary": {
                            "groups": [
                                {
                                    "displayName": "Gemini Models",
                                    "buckets": [
                                        {
                                            "bucketId": "gemini-weekly",
                                            "refreshWindowLabel": "weekly",
                                            "remainingFraction": 1.0,
                                            "resetTime": "2026-12-08T13:04:05Z"
                                        },
                                        {
                                            "bucketId": "gemini-5h",
                                            "refreshWindowLabel": "5h",
                                            "remainingFraction": 1.0,
                                            "resetTime": "2026-12-01T18:04:05Z"
                                        }
                                    ]
                                },
                                {
                                    "displayName": "Claude and GPT models",
                                    "buckets": [
                                        {
                                            "bucketId": "3p-weekly",
                                            "refreshWindowLabel": "weekly",
                                            "remainingFraction": 1.0
                                        },
                                        {
                                            "bucketId": "3p-5h",
                                            "refreshWindowLabel": "5h",
                                            "remainingFraction": 1.0
                                        }
                                    ]
                                }
                            ]
                        }
                    }))
                }),
            )
            .route(
                "/v1internal:loadCodeAssist",
                post(|| async {
                    Json(json!({
                        "paidTier": { "id": "g1-ultra-lite-tier", "name": "Google AI Ultra" },
                        "cloudaicompanionProject": "aicode-consumers"
                    }))
                }),
            )
            .route(
                "/daily:retrieveUserQuota",
                post(|| async {
                    Json(json!({
                        "buckets": [
                            {
                                "modelId": "gemini-4-hydrogen-sonar",
                                "remainingFraction": 0.721,
                                "resetTime": "2026-12-01T16:03:52Z"
                            }
                        ]
                    }))
                }),
            )
            .route(
                "/daily:retrieveUserQuotaSummary",
                post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                    let ua = headers
                        .get("user-agent")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    assert!(
                        ua.starts_with("antigravity/"),
                        "expected versioned antigravity User-Agent, got {ua:?}"
                    );
                    assert_eq!(body["project"], "aicode-consumers");
                    Json(json!({
                        "groups": [
                            {
                                "displayName": "Gemini Models",
                                "buckets": [
                                    {
                                        "bucketId": "gemini-weekly",
                                        "window": "weekly",
                                        "remainingFraction": 0.80,
                                        "resetTime": "2026-12-08T06:04:00Z"
                                    },
                                    {
                                        "bucketId": "gemini-5h",
                                        "window": "5h",
                                        "remainingFraction": 0.721,
                                        "resetTime": "2026-12-01T16:03:52Z"
                                    }
                                ]
                            },
                            {
                                "displayName": "Claude and GPT models",
                                "buckets": [
                                    {
                                        "bucketId": "3p-weekly",
                                        "window": "weekly",
                                        "remainingFraction": 1.0
                                    },
                                    {
                                        "bucketId": "3p-5h",
                                        "window": "5h",
                                        "remainingFraction": 1.0
                                    }
                                ]
                            }
                        ]
                    }))
                }),
            )
            .route(
                "/daily:retrieveUserQuotaSummary3pOnly",
                post(|| async {
                    Json(json!({
                        "groups": [
                            {
                                "displayName": "Claude and GPT models",
                                "buckets": [
                                    {
                                        "bucketId": "3p-weekly",
                                        "window": "weekly",
                                        "remainingFraction": 1.0
                                    },
                                    {
                                        "bucketId": "3p-5h",
                                        "window": "5h",
                                        "remainingFraction": 1.0
                                    }
                                ]
                            }
                        ]
                    }))
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let now_ms = ms_from_iso("2026-12-01T13:04:11Z").unwrap();
        let store = ObservedLimitsStore::default();
        let stop = CancellationToken::new();

        // 1. Daily retrieveUserQuotaSummary reports real Gemini weekly (80%, resets in 6d 17h).
        let with_daily_weekly = read_account_limits(
            &store,
            None,
            &stop,
            Some(&TestOverrides {
                token_file: Some(token_path.clone()),
                aicode_quota_url: Some(format!("{base}/v1alpha:fetchQuotaStatus")),
                load_code_assist_url: Some(format!("{base}/v1internal:loadCodeAssist")),
                daily_quota_url: Some(format!("{base}/daily:retrieveUserQuota")),
                daily_quota_summary_url: Some(format!("{base}/daily:retrieveUserQuotaSummary")),
                now_ms: Some(now_ms),
                file_only: true,
                ..Default::default()
            }),
        )
        .await;
        assert_eq!(with_daily_weekly.status, "available");
        let gemini = &with_daily_weekly.limits[0];
        assert_eq!(gemini.id, "antigravity-gemini");
        assert_eq!(gemini.windows.len(), 2);
        assert_eq!(gemini.windows[0].window_duration_minutes, Some(300));
        assert!((gemini.windows[0].remaining.unwrap() - 72.1).abs() < 0.01);
        assert_eq!(gemini.windows[1].window_duration_minutes, Some(10_080));
        assert!((gemini.windows[1].remaining.unwrap() - 80.0).abs() < 0.01);
        assert!((gemini.windows[1].used.unwrap() - 20.0).abs() < 0.01);
        assert_eq!(
            gemini.windows[1].resets_at_ms,
            ms_from_iso("2026-12-08T06:04:00Z")
        );

        // 2. When daily retrieveUserQuotaSummary omits Gemini while daily retrieveUserQuota
        // reports active 5h consumption, drop untouched sliding prod weekly (`100% in 6d 23h`)
        // instead of showing a misleading 100% weekly bar.
        let without_daily_gemini_weekly = read_account_limits(
            &store,
            None,
            &stop,
            Some(&TestOverrides {
                token_file: Some(token_path),
                aicode_quota_url: Some(format!("{base}/v1alpha:fetchQuotaStatus")),
                load_code_assist_url: Some(format!("{base}/v1internal:loadCodeAssist")),
                daily_quota_url: Some(format!("{base}/daily:retrieveUserQuota")),
                daily_quota_summary_url: Some(format!(
                    "{base}/daily:retrieveUserQuotaSummary3pOnly"
                )),
                now_ms: Some(now_ms),
                file_only: true,
                ..Default::default()
            }),
        )
        .await;
        let gemini2 = &without_daily_gemini_weekly.limits[0];
        assert_eq!(gemini2.id, "antigravity-gemini");
        assert_eq!(gemini2.windows.len(), 1);
        assert_eq!(gemini2.windows[0].window_duration_minutes, Some(300));
        assert!((gemini2.windows[0].remaining.unwrap() - 72.1).abs() < 0.01);

        server.abort();
    }
}
