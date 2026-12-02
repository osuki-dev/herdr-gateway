//! Claude Code account limits: active read-only `/api/oauth/usage` query using
//! `$CLAUDE_CONFIG_DIR/.credentials.json` (`~/.claude/.credentials.json`),
//! combined with live ACP `usage_update` (`_meta._claude/rateLimit`) and RPC
//! error `data.rateLimit` (`SDKRateLimitInfo`) fallback.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::{Client, StatusCode};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::agents::adapters::acp::session::ObservedLimitsStore;
use crate::agents::adapters::antigravity::account_limits::{parse_rfc3339_ms, valid_access_token};
use crate::agents::adapters::deepseek::client::read_capped;
use crate::agents::domain::account_limits::{
    AccountLimit, AccountLimitWindow, AccountLimits, Credits, IndividualLimit,
};

const CANONICAL_WINDOW_ORDER: &[&str] = &[
    "five_hour",
    "seven_day",
    "seven_day_opus",
    "seven_day_sonnet",
    "seven_day_oauth_apps",
    "seven_day_cowork",
    "seven_day_overage_included",
    "overage",
];
const OAUTH_WINDOW_SLOTS: &[&str] = &[
    "five_hour",
    "seven_day",
    "seven_day_opus",
    "seven_day_sonnet",
    "seven_day_oauth_apps",
    "seven_day_cowork",
];
const MAX_WINDOWS: usize = 16;
const MAX_CREDENTIAL_FILE_BYTES: usize = 256 * 1024;
const MAX_RESPONSE_BYTES: usize = 64 * 1024;
const CLAUDE_OAUTH_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const ANTHROPIC_OAUTH_BETA: &str = "oauth-2025-04-20";

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Default)]
pub(crate) struct TestOverrides {
    pub credentials_path: Option<PathBuf>,
    pub usage_url: Option<String>,
    pub now_ms: Option<u64>,
}

#[derive(Debug, Clone)]
struct ClaudeOAuthCredential {
    access_token: String,
    has_refresh_token: bool,
    plan_type: Option<String>,
}

#[derive(Debug, Clone)]
enum CredentialLookup {
    Ready(ClaudeOAuthCredential),
    Expired { has_refresh_token: bool },
    Missing,
}

pub(crate) fn observe_usage_update(store: &ObservedLimitsStore, update: &Value) {
    if let Some(info) = update.get("_meta").and_then(|m| m.get("_claude/rateLimit")) {
        observe_rate_limit_at(store, info, crate::tasks::domain::now_ms());
    }
}

pub(crate) fn observe_rpc_error(store: &ObservedLimitsStore, error: &Value) {
    if error.pointer("/data/errorKind").and_then(Value::as_str) == Some("rate_limit") {
        if let Some(info) = error.pointer("/data/rateLimit") {
            observe_rate_limit_at(store, info, crate::tasks::domain::now_ms());
        }
    }
}

fn bounded_str(v: &Value, max: usize) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= max)
        .map(str::to_owned)
}

fn valid_currency(v: &Value) -> Option<String> {
    let raw = v.as_str()?.trim();
    if raw.is_empty() || raw.len() > 16 || !raw.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    Some(raw.to_ascii_uppercase())
}

fn epoch_to_ms(v: &Value) -> Option<u64> {
    let raw = if let Some(n) = v.as_u64() {
        n
    } else {
        let f = v.as_f64()?;
        if f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f <= (u64::MAX as f64) {
            f as u64
        } else {
            return None;
        }
    };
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

fn default_credentials_path() -> Option<PathBuf> {
    if let Ok(raw) = std::env::var("CLAUDE_CONFIG_DIR") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed).join(".credentials.json"));
        }
    }
    dirs::home_dir().map(|h| h.join(".claude").join(".credentials.json"))
}

fn format_plan_label(sub_type: Option<&str>, rate_tier: Option<&str>) -> Option<String> {
    let sub = sub_type.map(str::trim).filter(|s| !s.is_empty());
    let tier = rate_tier.map(str::trim).filter(|s| !s.is_empty());
    if let Some(s) = sub {
        if s.eq_ignore_ascii_case("max") {
            if let Some(t) = tier {
                let lower = t.to_ascii_lowercase();
                if lower.ends_with("_20x") || lower.contains("_20x_") {
                    return Some("Max 20x".into());
                }
                if lower.ends_with("_5x") || lower.contains("_5x_") {
                    return Some("Max 5x".into());
                }
            }
        }
        return Some(s.chars().take(256).collect());
    }
    tier.map(|t| t.chars().take(256).collect())
}

fn resolve_claude_credential(overrides: &TestOverrides, now_ms: u64) -> CredentialLookup {
    let Some(path) = overrides
        .credentials_path
        .clone()
        .or_else(default_credentials_path)
    else {
        return CredentialLookup::Missing;
    };
    let Some(root) = read_regular_json(&path, MAX_CREDENTIAL_FILE_BYTES) else {
        return CredentialLookup::Missing;
    };
    let Some(oauth) = root.get("claudeAiOauth").and_then(Value::as_object) else {
        return CredentialLookup::Missing;
    };
    let has_refresh_token = oauth
        .get("refreshToken")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    let Some(access_token) = oauth
        .get("accessToken")
        .and_then(Value::as_str)
        .and_then(valid_access_token)
    else {
        if has_refresh_token {
            return CredentialLookup::Expired {
                has_refresh_token: true,
            };
        }
        return CredentialLookup::Missing;
    };

    if let Some(expires_at) = oauth.get("expiresAt").and_then(epoch_to_ms) {
        if expires_at <= now_ms {
            return CredentialLookup::Expired { has_refresh_token };
        }
    }

    let plan_type = format_plan_label(
        oauth.get("subscriptionType").and_then(Value::as_str),
        oauth.get("rateLimitTier").and_then(Value::as_str),
    );

    CredentialLookup::Ready(ClaudeOAuthCredential {
        access_token,
        has_refresh_token,
        plan_type,
    })
}

/// Convert integer minor currency/credit units (`amount_minor`, `exponent`) to
/// an exact decimal string without floating-point rounding.
pub(crate) fn format_minor_units(amount_minor: i64, exponent: u32) -> Option<String> {
    if exponent > 18 {
        return None;
    }
    let neg = amount_minor < 0;
    let abs_digits = amount_minor.unsigned_abs().to_string();
    let exp = exponent as usize;
    let body = if exp == 0 {
        abs_digits
    } else if abs_digits.len() <= exp {
        let zeros = "0".repeat(exp - abs_digits.len());
        format!("0.{zeros}{abs_digits}")
    } else {
        let split = abs_digits.len() - exp;
        format!("{}.{}", &abs_digits[..split], &abs_digits[split..])
    };
    Some(if neg && amount_minor != 0 {
        format!("-{body}")
    } else {
        body
    })
}

fn parse_money_obj(v: &Value) -> Option<(String, Option<String>, i64)> {
    let obj = v.as_object()?;
    let minor = obj.get("amount_minor")?.as_i64()?;
    let exp = obj
        .get("exponent")
        .and_then(Value::as_u64)
        .unwrap_or(2)
        .try_into()
        .ok()?;
    let formatted = format_minor_units(minor, exp)?;
    let currency = obj.get("currency").and_then(valid_currency);
    Some((formatted, currency, minor))
}

fn window_metadata(id: &str) -> (Option<u64>, Option<String>) {
    match id {
        "five_hour" => (Some(300), None),
        "seven_day" => (Some(10_080), None),
        "seven_day_opus" => (Some(10_080), Some("Opus".into())),
        "seven_day_sonnet" => (Some(10_080), Some("Sonnet".into())),
        "seven_day_oauth_apps" => (Some(10_080), Some("OAuth apps".into())),
        "seven_day_cowork" => (Some(10_080), Some("Cowork".into())),
        "seven_day_overage_included" => (Some(10_080), Some("Included models".into())),
        "overage" => (None, Some("Extra usage".into())),
        other => (None, Some(other.to_owned())),
    }
}

pub(crate) fn map_oauth_usage_response(
    value: &Value,
    plan_type: Option<String>,
    now_ms: u64,
) -> Option<AccountLimits> {
    let root = value.as_object()?;
    let mut windows = Vec::new();
    let mut first_locked_reason: Option<String> = None;

    for &slot in OAUTH_WINDOW_SLOTS {
        let Some(entry) = root.get(slot).and_then(Value::as_object) else {
            continue;
        };
        let used = entry
            .get("utilization")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v >= 0.0);
        let resets_at_ms = entry
            .get("resets_at")
            .and_then(Value::as_str)
            .and_then(parse_rfc3339_ms);
        if used.is_none() && resets_at_ms.is_none() {
            continue;
        }
        if first_locked_reason.is_none() {
            first_locked_reason = entry.get("locked_reason").and_then(|v| bounded_str(v, 256));
        }
        let (window_duration_minutes, label) = window_metadata(slot);
        windows.push(AccountLimitWindow {
            id: slot.to_owned(),
            label,
            unit: "percent".into(),
            used,
            limit: Some(100.0),
            remaining: used.map(|u| (100.0 - u).clamp(0.0, 100.0)),
            window_duration_minutes,
            resets_at_ms,
        });
    }

    if windows.is_empty() {
        if let Some(items) = root.get("limits").and_then(Value::as_array) {
            for (idx, item) in items.iter().take(MAX_WINDOWS).enumerate() {
                if item.get("is_active").and_then(Value::as_bool) != Some(true) {
                    continue;
                }
                let used = item
                    .get("percent")
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite() && *v >= 0.0);
                let resets_at_ms = item
                    .get("resets_at")
                    .and_then(Value::as_str)
                    .and_then(parse_rfc3339_ms);
                if used.is_none() && resets_at_ms.is_none() {
                    continue;
                }
                let group = item.get("group").and_then(Value::as_str).unwrap_or("");
                let model_label = item
                    .pointer("/scope/model/display_name")
                    .and_then(|v| bounded_str(v, 256));
                let window_duration_minutes = if group.eq_ignore_ascii_case("weekly") {
                    Some(10_080)
                } else if group.eq_ignore_ascii_case("five_hour")
                    || group.eq_ignore_ascii_case("5h")
                {
                    Some(300)
                } else {
                    None
                };
                let id = item
                    .get("kind")
                    .and_then(|v| bounded_str(v, 64))
                    .unwrap_or_else(|| format!("limit-{}", idx + 1));
                windows.push(AccountLimitWindow {
                    id,
                    label: model_label,
                    unit: "percent".into(),
                    used,
                    limit: Some(100.0),
                    remaining: used.map(|u| (100.0 - u).clamp(0.0, 100.0)),
                    window_duration_minutes,
                    resets_at_ms,
                });
            }
        }
    }

    let extra = root.get("extra_usage").and_then(Value::as_object);
    let spend = root.get("spend").and_then(Value::as_object);
    let extra_enabled = extra
        .and_then(|e| e.get("is_enabled"))
        .and_then(Value::as_bool)
        .or_else(|| {
            spend
                .and_then(|s| s.get("enabled"))
                .and_then(Value::as_bool)
        });
    let credits_can_pay = extra
        .and_then(|e| e.get("credits_can_pay"))
        .and_then(Value::as_str)
        == Some("yes");
    let spend_limit_reached = extra
        .and_then(|e| e.get("spend_limit_reached"))
        .and_then(Value::as_bool);
    let disabled_reason = extra
        .and_then(|e| e.get("disabled_reason"))
        .and_then(Value::as_str)
        .or_else(|| {
            spend
                .and_then(|s| s.get("disabled_reason"))
                .and_then(Value::as_str)
        });

    let credits = if let Some((bal, cur, minor)) = spend
        .and_then(|s| s.get("balance"))
        .and_then(parse_money_obj)
    {
        Some(Credits {
            has_credits: Some(minor > 0),
            unlimited: Some(false),
            balance: Some(bal),
            currency: cur,
        })
    } else if disabled_reason == Some("out_of_credits") {
        Some(Credits {
            has_credits: Some(false),
            unlimited: Some(false),
            balance: None,
            currency: None,
        })
    } else if extra_enabled == Some(true) && credits_can_pay {
        Some(Credits {
            has_credits: Some(true),
            unlimited: Some(false),
            balance: None,
            currency: extra
                .and_then(|e| e.get("currency"))
                .and_then(valid_currency),
        })
    } else {
        None
    };

    let individual_limit = if extra_enabled == Some(true) {
        let used_money = spend.and_then(|s| s.get("used")).and_then(parse_money_obj);
        let limit_money = spend
            .and_then(|s| s.get("limit").or_else(|| s.get("cap")))
            .and_then(parse_money_obj);
        let pct_used = spend
            .and_then(|s| s.get("percent"))
            .and_then(Value::as_f64)
            .or_else(|| {
                extra
                    .and_then(|e| e.get("utilization"))
                    .and_then(Value::as_f64)
            })
            .filter(|v| v.is_finite() && *v >= 0.0);

        if limit_money.is_some() || pct_used.is_some() {
            Some(IndividualLimit {
                used: used_money.map(|(s, _, _)| s),
                limit: limit_money.map(|(s, _, _)| s),
                remaining_percent: pct_used.map(|u| (100.0 - u).clamp(0.0, 100.0)),
                resets_at_ms: None,
            })
        } else {
            None
        }
    } else {
        None
    };

    let spend_control_reached = match spend_limit_reached {
        Some(true) => Some(true),
        Some(false) if extra_enabled == Some(true) => Some(false),
        _ => None,
    };

    let primary_exhausted = windows.iter().any(|w| {
        (w.id == "five_hour" || w.id == "seven_day" || w.id == "weekly_all")
            && (w.remaining.is_some_and(|r| r <= 0.0) || w.used.is_some_and(|u| u >= 100.0))
    });
    let ordinary_restricted =
        (first_locked_reason.is_some() || primary_exhausted) && !credits_can_pay;
    let ordinary_usage_allowed = if ordinary_restricted {
        Some(false)
    } else if !windows.is_empty() {
        Some(true)
    } else {
        None
    };
    let limit_reached_reason = if ordinary_restricted {
        Some(first_locked_reason.unwrap_or_else(|| "rate_limit".into()))
    } else {
        None
    };

    if windows.is_empty()
        && credits.is_none()
        && individual_limit.is_none()
        && spend_control_reached.is_none()
        && limit_reached_reason.is_none()
    {
        return None;
    }

    Some(AccountLimits {
        status: "available",
        reason: None,
        observed_at_ms: now_ms,
        ordinary_usage_allowed,
        reset_credits: None,
        limits: vec![AccountLimit {
            id: "claude".into(),
            name: None,
            plan_type,
            model_id: None,
            credits,
            individual_limit,
            spend_control_reached,
            limit_reached_reason,
            windows,
        }],
    })
}

pub(crate) async fn read_account_limits(
    store: &ObservedLimitsStore,
    signin_failure: Option<u64>,
    stop: &CancellationToken,
    overrides: Option<&TestOverrides>,
) -> AccountLimits {
    let default_ov = TestOverrides::default();
    let ov = overrides.unwrap_or(&default_ov);
    let now_ms = ov.now_ms.unwrap_or_else(crate::tasks::domain::now_ms);

    if signin_failure.is_some() {
        return AccountLimits::unavailable("not_authenticated");
    }

    let cred = match resolve_claude_credential(ov, now_ms) {
        CredentialLookup::Ready(c) => c,
        CredentialLookup::Expired { has_refresh_token } => {
            let live = account_limits(store, None);
            if live.status == "available" {
                return live;
            }
            return AccountLimits::unavailable(if has_refresh_token {
                "temporarily_unavailable"
            } else {
                "not_authenticated"
            });
        }
        CredentialLookup::Missing => {
            return account_limits(store, signin_failure);
        }
    };

    let Ok(http) = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
    else {
        return account_limits(store, signin_failure);
    };

    let url = ov.usage_url.as_deref().unwrap_or(CLAUDE_OAUTH_USAGE_URL);
    let req_fut = http
        .get(url)
        .bearer_auth(&cred.access_token)
        .header("anthropic-beta", ANTHROPIC_OAUTH_BETA)
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::USER_AGENT, "claude-code/2.1.0")
        .send();

    let resp = match tokio::select! {
        _ = stop.cancelled() => return AccountLimits::unavailable("temporarily_unavailable"),
        r = req_fut => r,
    } {
        Ok(resp) => resp,
        Err(_) => return account_limits(store, signin_failure),
    };

    let status = resp.status();
    if status == StatusCode::UNAUTHORIZED {
        let live = account_limits(store, None);
        if live.status == "available" {
            return live;
        }
        return AccountLimits::unavailable(if cred.has_refresh_token {
            "temporarily_unavailable"
        } else {
            "not_authenticated"
        });
    }
    if !status.is_success() {
        return account_limits(store, signin_failure);
    }

    let Ok(bytes) = read_capped(resp, MAX_RESPONSE_BYTES).await else {
        return account_limits(store, signin_failure);
    };
    let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
        return account_limits(store, signin_failure);
    };

    if let Some(projected) = map_oauth_usage_response(&val, cred.plan_type, now_ms) {
        return projected;
    }

    account_limits(store, signin_failure)
}

fn upsert_window(windows: &mut serde_json::Map<String, Value>, key: &str, src: &Value) {
    let key = key.trim();
    if key.is_empty() || key.len() > 64 {
        return;
    }
    if !windows.contains_key(key) && windows.len() >= MAX_WINDOWS {
        return;
    }
    windows.insert(
        key.to_owned(),
        json!({
            "utilization": src.get("utilization").cloned().unwrap_or(Value::Null),
            "resetsAt": src.get("resetsAt").cloned().unwrap_or(Value::Null),
            "status": src.get("status").cloned().unwrap_or(Value::Null),
        }),
    );
}

pub(crate) fn observe_rate_limit_at(
    store: &ObservedLimitsStore,
    info: &Value,
    observed_at_ms: u64,
) {
    if !info.is_object() {
        return;
    }
    store.update(|state| {
        if !state.is_object() {
            *state = json!({});
        }
        let Some(root) = state.as_object_mut() else {
            return false;
        };
        let mut windows = root
            .remove("windows")
            .and_then(|v| match v {
                Value::Object(map) => Some(map),
                _ => None,
            })
            .unwrap_or_default();

        let mut saw_submap = false;
        if let Some(map) = info.get("windows").and_then(Value::as_object) {
            for (k, v) in map {
                if v.is_object() {
                    upsert_window(&mut windows, k, v);
                    saw_submap = true;
                }
            }
        }
        if let Some(rlt) = bounded_str(&info["rateLimitType"], 64) {
            upsert_window(&mut windows, &rlt, info);
        } else if !saw_submap
            && (info.get("utilization").is_some() || info.get("resetsAt").is_some())
        {
            upsert_window(&mut windows, "default", info);
        }

        root.insert("windows".into(), Value::Object(windows));
        for key in [
            "status",
            "rateLimitType",
            "overageEnabled",
            "overageStatus",
            "overageDisabledReason",
            "overageResetsAt",
            "errorCode",
        ] {
            if let Some(val) = info.get(key) {
                if val.is_null() {
                    root.remove(key);
                } else {
                    root.insert(key.into(), val.clone());
                }
            } else {
                root.remove(key);
            }
        }
        root.insert("observed_at_ms".into(), json!(observed_at_ms));
        true
    });
}

fn map_window(id: &str, entry: &Value) -> Option<AccountLimitWindow> {
    let used = entry
        .get("utilization")
        .and_then(Value::as_f64)
        .filter(|u| u.is_finite() && *u >= 0.0)
        .map(|fraction| fraction * 100.0);
    let resets_at_ms = epoch_to_ms(&entry["resetsAt"]);
    if used.is_none() && resets_at_ms.is_none() {
        return None;
    }
    let (window_duration_minutes, label) = window_metadata(id);
    Some(AccountLimitWindow {
        id: id.to_owned(),
        label,
        unit: "percent".into(),
        used,
        limit: Some(100.0),
        remaining: used.map(|u| (100.0 - u).clamp(0.0, 100.0)),
        window_duration_minutes,
        resets_at_ms,
    })
}

pub(crate) fn account_limits(
    store: &ObservedLimitsStore,
    signin_failure: Option<u64>,
) -> AccountLimits {
    store.read(|state| project(state, signin_failure))
}

fn project(state: &Value, signin_failure: Option<u64>) -> AccountLimits {
    let Some(root) = state.as_object() else {
        return AccountLimits::unavailable(if signin_failure.is_some() {
            "not_authenticated"
        } else {
            "temporarily_unavailable"
        });
    };

    let mut windows = Vec::new();
    if let Some(raw_windows) = root.get("windows").and_then(Value::as_object) {
        let mut remaining_keys: BTreeMap<&str, &Value> =
            raw_windows.iter().map(|(k, v)| (k.as_str(), v)).collect();
        for &known in CANONICAL_WINDOW_ORDER {
            if let Some(entry) = remaining_keys.remove(known) {
                if let Some(window) = map_window(known, entry) {
                    windows.push(window);
                }
            }
        }
        for (key, entry) in remaining_keys {
            if let Some(window) = map_window(key, entry) {
                windows.push(window);
            }
        }
    }

    let status = root.get("status").and_then(Value::as_str);
    let overage_status = root.get("overageStatus").and_then(Value::as_str);
    let overage_covers = matches!(overage_status, Some("allowed" | "allowed_warning"));
    let ordinary_usage_allowed = match status {
        Some("rejected") if !overage_covers => Some(false),
        Some("allowed" | "allowed_warning") => Some(true),
        _ => None,
    };

    let disabled_reason = root.get("overageDisabledReason").and_then(Value::as_str);
    let error_code = root.get("errorCode").and_then(Value::as_str);
    let overage_enabled = root.get("overageEnabled").and_then(Value::as_bool);
    let credits =
        if disabled_reason == Some("out_of_credits") || error_code == Some("credits_required") {
            Some(Credits {
                has_credits: Some(false),
                unlimited: Some(false),
                balance: None,
                currency: None,
            })
        } else if overage_enabled == Some(true) && overage_covers {
            Some(Credits {
                has_credits: Some(true),
                unlimited: None,
                balance: None,
                currency: None,
            })
        } else {
            None
        };

    let limit_reached_reason = (status == Some("rejected")).then(|| {
        root.get("rateLimitType")
            .and_then(|v| bounded_str(v, 256))
            .unwrap_or_else(|| "rate_limit".to_owned())
    });

    if windows.is_empty() && credits.is_none() && limit_reached_reason.is_none() {
        return AccountLimits::unavailable(if signin_failure.is_some() {
            "not_authenticated"
        } else {
            "temporarily_unavailable"
        });
    }

    let observed_at_ms = root
        .get("observed_at_ms")
        .and_then(Value::as_u64)
        .unwrap_or_else(crate::tasks::domain::now_ms);

    AccountLimits {
        status: "available",
        reason: None,
        observed_at_ms,
        ordinary_usage_allowed,
        reset_credits: None,
        limits: vec![AccountLimit {
            id: "claude".into(),
            name: None,
            plan_type: None,
            model_id: None,
            credits,
            individual_limit: None,
            spend_control_reached: None,
            limit_reached_reason,
            windows,
        }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::HeaderMap, routing::get, Json, Router};

    #[test]
    fn maps_windows_fraction_scaling_and_seconds_resets_cleanly() {
        let store = ObservedLimitsStore::default();
        assert_eq!(
            account_limits(&store, None).reason,
            Some("temporarily_unavailable")
        );
        assert_eq!(
            account_limits(&store, Some(100)).reason,
            Some("not_authenticated")
        );

        observe_rate_limit_at(
            &store,
            &json!({
                "status": "allowed_warning",
                "rateLimitType": "seven_day_opus",
                "utilization": 0.4,
                "resetsAt": 1_800_086_400u64,
                "windows": {
                    "five_hour": { "utilization": 0.25, "resetsAt": 1_800_003_600u64, "status": "allowed" },
                    "seven_day": { "utilization": 0.65, "resetsAt": 1_800_500_000u64, "status": "allowed_warning" }
                },
                "overageEnabled": true,
                "overageStatus": "allowed"
            }),
            1_800_000_000_000,
        );
        assert_eq!(store.epoch(), 1);

        let limits = account_limits(&store, None);
        assert_eq!(limits.status, "available");
        assert_eq!(limits.ordinary_usage_allowed, Some(true));
        assert_eq!(limits.observed_at_ms, 1_800_000_000_000);
        let bucket = &limits.limits[0];
        assert_eq!(
            bucket.credits.as_ref().and_then(|c| c.has_credits),
            Some(true)
        );
        assert_eq!(bucket.windows.len(), 3);
        assert_eq!(bucket.windows[0].id, "five_hour");
        assert_eq!(bucket.windows[0].used, Some(25.0));
        assert_eq!(bucket.windows[0].remaining, Some(75.0));
        assert_eq!(bucket.windows[0].window_duration_minutes, Some(300));
        assert_eq!(bucket.windows[0].resets_at_ms, Some(1_800_003_600_000));

        assert_eq!(bucket.windows[1].id, "seven_day");
        assert_eq!(bucket.windows[1].used, Some(65.0));
        assert_eq!(bucket.windows[1].remaining, Some(35.0));
        assert_eq!(bucket.windows[1].window_duration_minutes, Some(10_080));

        assert_eq!(bucket.windows[2].id, "seven_day_opus");
        assert_eq!(bucket.windows[2].label.as_deref(), Some("Opus"));
        assert_eq!(bucket.windows[2].used, Some(40.0));
        assert_eq!(bucket.windows[2].remaining, Some(60.0));
        assert_eq!(bucket.windows[2].window_duration_minutes, Some(10_080));
        assert!(crate::orchestration::is_account_limits_exhausted(&limits, None).is_none());
    }

    #[test]
    fn rejected_rate_limit_marks_exhausted_and_out_of_credits_updates_credits() {
        let store = ObservedLimitsStore::default();
        observe_rate_limit_at(
            &store,
            &json!({
                "status": "rejected",
                "rateLimitType": "five_hour",
                "utilization": 1.0,
                "resetsAt": 1_800_003_600u64,
                "overageDisabledReason": "out_of_credits",
                "errorCode": "credits_required"
            }),
            1_800_000_000_123,
        );
        let limits = account_limits(&store, None);
        assert_eq!(limits.ordinary_usage_allowed, Some(false));
        let bucket = &limits.limits[0];
        assert_eq!(bucket.limit_reached_reason.as_deref(), Some("five_hour"));
        assert_eq!(
            bucket.credits.as_ref().and_then(|c| c.has_credits),
            Some(false)
        );
        assert_eq!(bucket.windows[0].remaining, Some(0.0));
        assert!(crate::orchestration::is_account_limits_exhausted(&limits, None).is_some());
    }

    #[test]
    fn usage_update_and_rpc_error_observers_extract_claude_metadata() {
        let store = ObservedLimitsStore::default();
        observe_usage_update(
            &store,
            &json!({
                "sessionUpdate": "usage_update",
                "used": 1000,
                "_meta": {
                    "_claude/rateLimit": {
                        "status": "allowed",
                        "rateLimitType": "five_hour",
                        "utilization": 0.1,
                        "resetsAt": 1_800_001_000u64
                    }
                }
            }),
        );
        assert_eq!(store.epoch(), 1);
        observe_rpc_error(
            &store,
            &json!({
                "code": -32603,
                "message": "Rate limit",
                "data": {
                    "errorKind": "rate_limit",
                    "rateLimit": {
                        "status": "rejected",
                        "rateLimitType": "five_hour",
                        "utilization": 1.0,
                        "resetsAt": 1_800_002_000u64
                    }
                }
            }),
        );
        assert_eq!(store.epoch(), 2);
        let limits = account_limits(&store, None);
        assert_eq!(limits.ordinary_usage_allowed, Some(false));
    }

    #[tokio::test]
    async fn fetches_live_oauth_usage_with_plan_badge_spend_and_acp_fallback() {
        assert_eq!(format_minor_units(0, 2).as_deref(), Some("0.00"));
        assert_eq!(format_minor_units(5, 2).as_deref(), Some("0.05"));
        assert_eq!(format_minor_units(1525, 2).as_deref(), Some("15.25"));

        let dir = tempfile::tempdir().unwrap();
        let cred_path = dir.path().join(".credentials.json");
        std::fs::write(
            &cred_path,
            serde_json::to_vec(&json!({
                "claudeAiOauth": {
                    "accessToken": "sk-ant-oat01-test",
                    "refreshToken": "sk-ant-ort01-test",
                    "expiresAt": 1_800_100_000_000u64,
                    "subscriptionType": "max",
                    "rateLimitTier": "default_claude_max_20x"
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let app = Router::new().route(
            "/api/oauth/usage",
            get(|headers: HeaderMap| async move {
                assert_eq!(
                    headers.get("authorization").and_then(|v| v.to_str().ok()),
                    Some("Bearer sk-ant-oat01-test")
                );
                assert_eq!(
                    headers.get("anthropic-beta").and_then(|v| v.to_str().ok()),
                    Some("oauth-2025-04-20")
                );
                Json(json!({
                    "five_hour": {
                        "utilization": 18.5,
                        "resets_at": "2026-11-28T20:00:00.000000+00:00",
                        "locked_reason": null
                    },
                    "seven_day": {
                        "utilization": 72.0,
                        "resets_at": "2026-12-03T10:00:00.208282+00:00",
                        "locked_reason": null
                    },
                    "extra_usage": {
                        "is_enabled": true,
                        "spend_limit_reached": false,
                        "credits_can_pay": "yes",
                        "currency": "USD"
                    },
                    "spend": {
                        "enabled": true,
                        "used": { "amount_minor": 1250, "currency": "USD", "exponent": 2 },
                        "limit": { "amount_minor": 10000, "currency": "USD", "exponent": 2 },
                        "balance": { "amount_minor": 3750, "currency": "USD", "exponent": 2 },
                        "percent": 12.5
                    }
                }))
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let store = ObservedLimitsStore::default();
        let stop = CancellationToken::new();
        let now_ms = 1_800_000_000_000u64;
        let limits = read_account_limits(
            &store,
            None,
            &stop,
            Some(&TestOverrides {
                credentials_path: Some(cred_path),
                usage_url: Some(format!("{base}/api/oauth/usage")),
                now_ms: Some(now_ms),
            }),
        )
        .await;

        assert_eq!(limits.status, "available");
        assert_eq!(limits.observed_at_ms, now_ms);
        assert_eq!(limits.ordinary_usage_allowed, Some(true));
        let bucket = &limits.limits[0];
        assert_eq!(bucket.plan_type.as_deref(), Some("Max 20x"));
        assert_eq!(bucket.windows.len(), 2);
        assert_eq!(bucket.windows[0].id, "five_hour");
        assert_eq!(bucket.windows[0].used, Some(18.5));
        assert_eq!(bucket.windows[0].remaining, Some(81.5));
        assert_eq!(bucket.windows[1].id, "seven_day");
        assert_eq!(bucket.windows[1].used, Some(72.0));
        assert_eq!(bucket.windows[1].remaining, Some(28.0));

        let credits = bucket.credits.as_ref().unwrap();
        assert_eq!(credits.balance.as_deref(), Some("37.50"));
        assert_eq!(credits.currency.as_deref(), Some("USD"));

        let monthly = bucket.individual_limit.as_ref().unwrap();
        assert_eq!(monthly.used.as_deref(), Some("12.50"));
        assert_eq!(monthly.limit.as_deref(), Some("100.00"));
        assert_eq!(monthly.remaining_percent, Some(87.5));

        server.abort();
    }
}
