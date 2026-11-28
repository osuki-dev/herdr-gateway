//! Read-only, bounded official FX JSON commands. No model request or profile
//! mutation is used to discover choices or provider-account rate windows.
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::agents::domain::account_limits::{
    AccountLimit, AccountLimitWindow, AccountLimits, Credits, IndividualLimit,
};
use crate::agents::domain::{AgentCatalog, CatalogDefaults, ModelInfo, ModelRef};
use crate::agents::ports::agent::AgentError;

pub(crate) async fn read_json(
    binary: &str,
    arguments: &[&str],
    directory: &str,
    stop: &CancellationToken,
) -> Result<Value, AgentError> {
    let bytes = crate::agents::adapters::acp::session::read_metadata_output(
        binary, arguments, directory, stop,
    )
    .await?;
    serde_json::from_slice(&bytes)
        .map_err(|_| AgentError::Protocol("FX metadata was not JSON".into()))
}

async fn read_json_allow_nonzero(
    binary: &str,
    arguments: &[&str],
    directory: &str,
    stop: &CancellationToken,
) -> Result<Value, AgentError> {
    use std::process::Stdio;
    use tokio::io::AsyncReadExt;

    const MAX_BYTES: usize = 1024 * 1024;
    const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

    let mut child = tokio::process::Command::new(binary)
        .args(arguments)
        .current_dir(directory)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| AgentError::NotAvailable("Could not run FX metadata command".into()))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| AgentError::Protocol("FX metadata stdout missing".into()))?
        .take(MAX_BYTES as u64 + 1);
    let mut bytes = Vec::new();
    let result = tokio::select! {
        _ = stop.cancelled() => Err(AgentError::NotAvailable("FX metadata command cancelled".into())),
        res = tokio::time::timeout(TIMEOUT, async {
            stdout
                .read_to_end(&mut bytes)
                .await
                .map_err(|_| AgentError::Protocol("Could not read FX metadata".into()))?;
            if bytes.len() > MAX_BYTES {
                return Err(AgentError::Protocol("FX metadata exceeds its byte budget".into()));
            }
            let status = child
                .wait()
                .await
                .map_err(|_| AgentError::NotAvailable("FX metadata process failed".into()))?;
            serde_json::from_slice::<Value>(&bytes).map_err(|_| {
                if status.success() {
                    AgentError::Protocol("FX metadata was not JSON".into())
                } else {
                    AgentError::NotAvailable(
                        "FX metadata is unavailable; inspect FX authentication in the terminal".into(),
                    )
                }
            })
        }) => res.unwrap_or_else(|_| Err(AgentError::NotAvailable("FX metadata command timed out".into()))),
    };
    if result.is_err() {
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
    result
}

pub(crate) async fn read_account_limits(
    binary: &str,
    directory: &str,
    stop: &CancellationToken,
) -> Result<AccountLimits, AgentError> {
    let usage = read_json_allow_nonzero(binary, &["usage", "--json"], directory, stop)
        .await
        .ok();
    let source = usage.as_ref().and_then(|u| u["source"].as_str());
    let credits = if usage.is_none() || source == Some("ai_gateway") {
        read_json_allow_nonzero(binary, &["credits", "--json"], directory, stop)
            .await
            .ok()
    } else {
        None
    };
    Ok(account_limits_with_credits(
        usage.as_ref(),
        credits.as_ref(),
    ))
}

pub(crate) async fn recovery_snapshot(
    binary: &str,
    directory: &str,
    id: &str,
    stop: &CancellationToken,
) -> Result<crate::agents::adapters::acp::recovery::NativeSnapshot, AgentError> {
    let bytes = crate::agents::adapters::acp::session::read_metadata_output_bounded(
        binary,
        &["session", "--id", id, "--json"],
        directory,
        stop,
        64 * 1024 * 1024,
        std::time::Duration::from_secs(3),
    )
    .await?;
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|_| AgentError::Protocol("FX recovery metadata was not JSON".into()))?;
    drop(bytes);
    recovery_snapshot_value(id, value)
}

fn recovery_snapshot_value(
    id: &str,
    mut value: Value,
) -> Result<crate::agents::adapters::acp::recovery::NativeSnapshot, AgentError> {
    use crate::agents::adapters::acp::recovery::NativeSnapshot;
    if value["kind"].as_str() != Some("session_detail") || value["id"].as_str() != Some(id) {
        return Err(AgentError::Protocol(
            "FX recovery metadata changed session identity".into(),
        ));
    }
    let count = value["history_len"].as_u64();
    let entries = match value["history"].take() {
        Value::Array(entries) => entries,
        _ => {
            return Err(AgentError::Protocol(
                "FX recovery history is missing".into(),
            ))
        }
    };
    if count != Some(entries.len() as u64) || entries.len() > 100_000 {
        return Err(AgentError::Protocol(
            "FX recovery history is incomplete or exceeds its budget".into(),
        ));
    }
    let last = entries
        .last()
        .filter(|turn| turn["kind"].as_str() == Some("assistant"));
    let last_user = last
        .and_then(|turn| turn["user"]["text"].as_str())
        .map(str::to_owned);
    let last_assistant = last
        .and_then(|turn| turn["assistant"].as_str())
        .map(str::to_owned);
    Ok(NativeSnapshot {
        session_id: id.into(),
        entries,
        streamed: None,
        last_user,
        last_assistant,
    })
}

fn native_provider<'a>(source: &str, status: &'a Value) -> Option<&'a str> {
    let provider = match source {
        "Codex subscription" => Some("codex"),
        "Grok subscription" => Some("grok"),
        "Vercel AI Gateway" | "AI Gateway" => Some("gateway"),
        _ => None,
    };
    let connected = status["connected_providers"].as_array()?;
    if let Some(provider) = provider {
        return connected
            .iter()
            .filter_map(Value::as_str)
            .find(|id| *id == provider);
    }
    let mut matching = connected
        .iter()
        .filter_map(Value::as_str)
        .filter(|id| *id == source || connected.len() == 1);
    let provider = matching.next()?;
    matching.next().is_none().then_some(provider)
}

pub(crate) fn catalog(models: &Value, status: &Value) -> Result<AgentCatalog, AgentError> {
    if models["kind"].as_str() != Some("models") || status["kind"].as_str() != Some("status") {
        return Err(AgentError::Protocol(
            "FX metadata has an unknown schema".into(),
        ));
    }
    let mut catalog = AgentCatalog::default();
    for model in models["models"]
        .as_array()
        .ok_or_else(|| AgentError::Protocol("FX model metadata missing models".into()))?
    {
        let id = model["id"]
            .as_str()
            .ok_or_else(|| AgentError::Protocol("FX model metadata missing id".into()))?;
        let provider = native_provider(model["source"].as_str().unwrap_or_default(), status)
            .ok_or_else(|| AgentError::NotAvailable("FX did not identify the native model provider; open a session to read its catalog".into()))?;
        catalog.models.push(ModelInfo {
            id: id.into(),
            name: model["name"].as_str().unwrap_or(id).into(),
            provider_id: provider.into(),
            family: None,
            limit: None,
            variants: None,
            cost: None,
            enabled: true,
            status: None,
        });
    }
    let selected = status["model"]
        .as_str()
        .and_then(|id| catalog.models.iter().find(|model| model.id == id));
    catalog.defaults = CatalogDefaults {
        model: selected.map(|model| ModelRef {
            provider_id: model.provider_id.clone(),
            model_id: model.id.clone(),
            variant: None,
        }),
        mode: None,
    };
    Ok(catalog)
}

pub(crate) async fn read_catalog(
    binary: &str,
    directory: &str,
    stop: &CancellationToken,
) -> Result<AgentCatalog, AgentError> {
    let models = read_json(binary, &["models", "--json"], directory, stop).await?;
    let status = read_json(binary, &["status", "--json"], directory, stop).await?;
    catalog(&models, &status)
}

fn decimal(value: &str) -> bool {
    if value.len() > 256 {
        return false;
    }
    let value = value.strip_prefix('-').unwrap_or(value);
    let mut parts = value.split('.');
    let integer = parts.next().unwrap_or_default();
    let fraction = parts.next();
    if parts.next().is_some() {
        return false;
    }
    let digits = |value: &str| value.bytes().all(|byte| byte.is_ascii_digit());
    (!integer.is_empty() || fraction.is_some_and(|fraction| !fraction.is_empty()))
        && digits(integer)
        && fraction.is_none_or(digits)
}

fn bounded_str(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 256)
        .map(str::to_owned)
}

fn decimal_value(v: &Value) -> Option<String> {
    if let Some(s) = v.as_str().map(str::trim) {
        return (!s.is_empty() && decimal(s)).then(|| s.to_owned());
    }
    if let Some(n) = v.as_u64() {
        return Some(n.to_string());
    }
    if let Some(f) = v.as_f64().filter(|f| f.is_finite() && *f >= 0.0) {
        let mut s = f.to_string();
        if s.contains(['e', 'E']) {
            s = format!("{f:.6}")
                .trim_end_matches('0')
                .trim_end_matches('.')
                .to_owned();
        }
        return (!s.is_empty() && decimal(&s)).then_some(s);
    }
    None
}

fn cents_to_decimal(v: &Value) -> Option<String> {
    v.as_u64().map(|c| format!("{}.{:02}", c / 100, c % 100))
}

fn positive_decimal(s: &str) -> bool {
    !s.starts_with('-') && s.bytes().any(|b| matches!(b, b'1'..=b'9'))
}

fn valid_ts_ms(v: &Value) -> Option<u64> {
    v.as_u64().filter(|t| *t <= 8_640_000_000_000_000)
}

fn parse_window(id: &str, window: &Value) -> Option<AccountLimitWindow> {
    let used = window["used_percent"]
        .as_f64()
        .filter(|used| used.is_finite() && *used >= 0.0)?;
    Some(AccountLimitWindow {
        id: id.into(),
        label: bounded_str(&window["label"]),
        unit: "percent".into(),
        used: Some(used),
        limit: Some(100.0),
        remaining: Some((100.0 - used).clamp(0.0, 100.0)),
        window_duration_minutes: window["window_seconds"]
            .as_u64()
            .filter(|seconds| *seconds >= 60 && seconds % 60 == 0)
            .map(|seconds| seconds / 60),
        resets_at_ms: valid_ts_ms(&window["resets_at_ms"]),
    })
}

fn parse_credits_obj(obj: &Value) -> Option<Credits> {
    if !obj.is_object() {
        return None;
    }
    let balance =
        decimal_value(&obj["balance"]).or_else(|| cents_to_decimal(&obj["prepaid_cents"]));
    let unlimited = obj["unlimited"].as_bool();
    let has_credits = obj["has_credits"]
        .as_bool()
        .or_else(|| balance.as_deref().map(positive_decimal));
    if has_credits.is_none() && unlimited.is_none() && balance.is_none() {
        return None;
    }
    Some(Credits {
        has_credits,
        unlimited,
        balance,
        currency: None,
    })
}

fn observed_at(usage: Option<&Value>) -> u64 {
    usage
        .and_then(|u| valid_ts_ms(&u["fetched_at_ms"]))
        .unwrap_or_else(crate::tasks::domain::now_ms)
}

fn chatgpt_limits(value: &Value) -> AccountLimits {
    if value["kind"].as_str() != Some("usage") || value["status"].as_str() != Some("ready") {
        return AccountLimits::unavailable("temporarily_unavailable");
    }
    let codex = &value["codex"];
    let mut limits = Vec::new();
    for (index, native) in codex["limits"].as_array().into_iter().flatten().enumerate() {
        let windows: Vec<_> = ["primary", "secondary"]
            .into_iter()
            .filter_map(|id| parse_window(id, &native[id]))
            .collect();
        if windows.is_empty() {
            continue;
        }
        limits.push(AccountLimit {
            id: format!("fx-codex-{index}"),
            name: bounded_str(&native["name"]),
            plan_type: bounded_str(&codex["plan"]),
            model_id: None,
            credits: parse_credits_obj(&codex["credits"]),
            individual_limit: None,
            spend_control_reached: codex["spend_limit_reached"].as_bool(),
            limit_reached_reason: None,
            windows,
        });
    }
    if limits.is_empty() {
        let credits = parse_credits_obj(&codex["credits"]);
        let spend_control = codex["spend_limit_reached"].as_bool();
        if credits.is_some() || spend_control.is_some() {
            limits.push(AccountLimit {
                id: "fx-codex-0".into(),
                name: None,
                plan_type: bounded_str(&codex["plan"]),
                model_id: None,
                credits,
                individual_limit: None,
                spend_control_reached: spend_control,
                limit_reached_reason: None,
                windows: Vec::new(),
            });
        }
    }
    if limits.is_empty() {
        return AccountLimits::unavailable("temporarily_unavailable");
    }
    AccountLimits {
        status: "available",
        reason: None,
        observed_at_ms: observed_at(Some(value)),
        ordinary_usage_allowed: codex["spend_limit_reached"]
            .as_bool()
            .and_then(|reached| reached.then_some(false)),
        reset_credits: None,
        limits,
    }
}

fn ai_gateway_limits(usage: Option<&Value>, valid_credits: Option<&Value>) -> AccountLimits {
    let ready_usage = usage.filter(|u| {
        u["kind"].as_str() == Some("usage")
            && u["source"].as_str() == Some("ai_gateway")
            && u["status"].as_str() == Some("ready")
    });
    let credits = valid_credits.and_then(parse_credits_obj);
    let individual_limit = ready_usage
        .and_then(|u| u.get("budget").filter(|b| b.is_object()))
        .and_then(|budget| {
            let used = decimal_value(&budget["spent"]).or_else(|| decimal_value(&budget["used"]));
            let limit = decimal_value(&budget["limit"]);
            let remaining_percent = budget["remaining_percent"]
                .as_f64()
                .filter(|v| v.is_finite())
                .map(|v| v.clamp(0.0, 100.0))
                .or_else(|| {
                    budget["used_percent"]
                        .as_f64()
                        .filter(|v| v.is_finite() && *v >= 0.0)
                        .map(|v| (100.0 - v).clamp(0.0, 100.0))
                });
            let resets_at_ms = valid_ts_ms(&budget["resets_at_ms"]);
            (used.is_some()
                || limit.is_some()
                || remaining_percent.is_some()
                || resets_at_ms.is_some())
            .then_some(IndividualLimit {
                used,
                limit,
                remaining_percent,
                resets_at_ms,
            })
        });
    let spend_control_reached = ready_usage.and_then(|u| {
        u["spend_limit_reached"]
            .as_bool()
            .or_else(|| u["budget"]["reached"].as_bool())
    });
    if credits.is_none() && individual_limit.is_none() && spend_control_reached.is_none() {
        return AccountLimits::unavailable("temporarily_unavailable");
    }
    let plan_type = valid_credits
        .and_then(|c| bounded_str(&c["plan"]))
        .or_else(|| ready_usage.and_then(|u| bounded_str(&u["plan"])));
    AccountLimits {
        status: "available",
        reason: None,
        observed_at_ms: observed_at(ready_usage),
        ordinary_usage_allowed: spend_control_reached.and_then(|reached| reached.then_some(false)),
        reset_credits: None,
        limits: vec![AccountLimit {
            id: "fx-ai-gateway".into(),
            name: Some("Vercel AI Gateway".into()),
            plan_type,
            model_id: None,
            credits,
            individual_limit,
            spend_control_reached,
            limit_reached_reason: None,
            windows: Vec::new(),
        }],
    }
}

fn grok_limits(value: &Value) -> AccountLimits {
    if value["kind"].as_str() != Some("usage")
        || value["status"].as_str() != Some("ready")
        || !value["grok"].is_object()
    {
        return AccountLimits::unavailable("temporarily_unavailable");
    }
    let grok = &value["grok"];
    let plan_type = bounded_str(&grok["plan"]).or_else(|| bounded_str(&grok["plan_type"]));
    let credits = parse_credits_obj(&grok["credits"]);
    let individual_limit = (grok.get("on_demand_used_cents").is_some()
        || grok.get("on_demand_cap_cents").is_some())
    .then(|| {
        let used = cents_to_decimal(&grok["on_demand_used_cents"]);
        let limit = cents_to_decimal(&grok["on_demand_cap_cents"]);
        let resets_at_ms = valid_ts_ms(&grok["on_demand_resets_at_ms"]);
        IndividualLimit {
            used,
            limit,
            remaining_percent: None,
            resets_at_ms,
        }
    })
    .filter(|il| il.used.is_some() || il.limit.is_some() || il.resets_at_ms.is_some());
    let spend_control_reached = grok["spend_limit_reached"].as_bool();

    let mut limits = Vec::new();
    for (index, native) in grok["limits"].as_array().into_iter().flatten().enumerate() {
        let mut windows: Vec<_> = ["primary", "secondary"]
            .into_iter()
            .filter_map(|id| parse_window(id, &native[id]))
            .collect();
        if windows.is_empty() {
            if let Some(direct) = parse_window("allowance", native) {
                windows.push(direct);
            }
        }
        if windows.is_empty() {
            continue;
        }
        limits.push(AccountLimit {
            id: format!("fx-grok-{index}"),
            name: bounded_str(&native["name"]),
            plan_type: plan_type.clone(),
            model_id: None,
            credits: credits.clone(),
            individual_limit: (index == 0).then(|| individual_limit.clone()).flatten(),
            spend_control_reached,
            limit_reached_reason: None,
            windows,
        });
    }

    if limits.is_empty() {
        let windows: Vec<_> = ["allowance", "primary", "secondary"]
            .into_iter()
            .filter_map(|id| parse_window(id, &grok[id]))
            .collect();
        if !windows.is_empty()
            || credits.is_some()
            || individual_limit.is_some()
            || spend_control_reached.is_some()
        {
            limits.push(AccountLimit {
                id: "fx-grok-0".into(),
                name: None,
                plan_type,
                model_id: None,
                credits,
                individual_limit,
                spend_control_reached,
                limit_reached_reason: None,
                windows,
            });
        }
    }

    if limits.is_empty() {
        return AccountLimits::unavailable("temporarily_unavailable");
    }
    AccountLimits {
        status: "available",
        reason: None,
        observed_at_ms: observed_at(Some(value)),
        ordinary_usage_allowed: spend_control_reached.and_then(|reached| reached.then_some(false)),
        reset_credits: None,
        limits,
    }
}

pub(crate) fn account_limits_with_credits(
    usage: Option<&Value>,
    credits: Option<&Value>,
) -> AccountLimits {
    let valid_credits =
        credits.filter(|c| c["kind"].as_str() == Some("credits") && c.get("error").is_none());

    if valid_credits.is_none() {
        if let Some(u) = usage {
            if u["kind"].as_str() == Some("usage")
                && u["status"].as_str() == Some("unavailable")
                && matches!(
                    u["reason"].as_str(),
                    Some(
                        "no_gateway_sign_in"
                            | "not_signed_in"
                            | "no_sign_in"
                            | "unauthenticated"
                            | "missing_api_key"
                    )
                )
            {
                return AccountLimits::unavailable("not_authenticated");
            }
        }
    }

    match usage.and_then(|u| u["source"].as_str()) {
        Some("chatgpt") => chatgpt_limits(usage.expect("checked above")),
        Some("grok") => grok_limits(usage.expect("checked above")),
        Some("ai_gateway") | None if valid_credits.is_some() || usage.is_some() => {
            ai_gateway_limits(usage, valid_credits)
        }
        _ => AccountLimits::unavailable("temporarily_unavailable"),
    }
}

pub(crate) fn account_limits(value: &Value) -> AccountLimits {
    account_limits_with_credits(Some(value), None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[tokio::test]
    #[ignore = "requires explicit FX_RECOVERY_QA_ID belonging to an authorized completed QA session; read-only"]
    async fn real_fx_recovery_snapshot_read_only() {
        let id = std::env::var("FX_RECOVERY_QA_ID").expect("explicit own QA identity required");
        let binary = std::env::var("FX_RECOVERY_QA_BINARY").unwrap_or_else(|_| "fx".into());
        let cwd = std::env::current_dir().unwrap();
        let snapshot = recovery_snapshot(
            &binary,
            cwd.to_str().unwrap(),
            &id,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(snapshot.session_id, id);
        assert!(snapshot
            .last_user
            .as_ref()
            .is_some_and(|text| !text.is_empty()));
        assert!(snapshot
            .last_assistant
            .as_ref()
            .is_some_and(|text| !text.is_empty()));
        println!(
            "verified native saved history: turns={}, checkpoint={}",
            snapshot.entries.len(),
            snapshot.checkpoint().digest
        );
    }

    #[test]
    fn recovery_requires_exact_identity_complete_history_and_final_normal_turn() {
        let good = json_for_recovery(
            "same",
            serde_json::json!([{"kind":"assistant","user":{"text":"question","images":[]},"assistant":"answer","execution":{"tool_steps":[]}}]),
        );
        let snapshot = recovery_snapshot_value("same", good.clone()).unwrap();
        assert_eq!(snapshot.last_assistant.as_deref(), Some("answer"));
        assert!(recovery_snapshot_value("other", good.clone()).is_err());
        let mut truncated = good;
        truncated["history_len"] = serde_json::json!(2);
        assert!(recovery_snapshot_value("same", truncated).is_err());
        let cancelled = recovery_snapshot_value(
            "same",
            json_for_recovery("same", serde_json::json!([{"kind":"interrupted"}])),
        )
        .unwrap();
        assert!(cancelled.last_assistant.is_none());
    }
    fn json_for_recovery(id: &str, history: Value) -> Value {
        serde_json::json!({"kind":"session_detail","id":id,"history_len":history.as_array().unwrap().len(),"history":history})
    }

    #[test]
    fn cold_catalog_uses_verified_provider_identity_without_guessing_effort() {
        let models =
            json!({"kind":"models","models":[{"id":"opaque-model","source":"Codex subscription"}]});
        let status = json!({"kind":"status","model":"opaque-model","connected_providers":["codex"],"effort":"high"});
        let result = catalog(&models, &status).unwrap();
        assert_eq!(result.models[0].provider_id, "codex");
        assert!(result.models[0].variants.is_none());
        assert!(result.defaults.model.unwrap().variant.is_none());
        assert!(catalog(
            &models,
            &json!({"kind":"status","connected_providers":["other"]})
        )
        .is_err());
    }
    #[test]
    fn account_windows_are_distinct_from_session_and_billing_period_tokens() {
        let native = json!({"kind":"usage","source":"chatgpt","status":"ready","fetched_at_ms":100,"totals":{"total_tokens":99999},"codex":{"plan":"test","spend_limit_reached":false,"limits":[{"name":"native","reached":false,"primary":{"used_percent":25,"window_seconds":18000,"resets_at_ms":1234}}]}});
        let limits = account_limits(&native);
        assert_eq!(limits.status, "available");
        assert_eq!(limits.limits[0].windows[0].remaining, Some(75.0));
        assert_eq!(
            limits.limits[0].windows[0].window_duration_minutes,
            Some(300)
        );
        assert_eq!(limits.limits[0].windows[0].resets_at_ms, Some(1234));
        assert_eq!(
            account_limits(&json!({"kind":"usage","source":"chatgpt","status":"unavailable"}))
                .status,
            "unavailable"
        );
    }

    #[test]
    fn ai_gateway_supports_credits_budget_and_auth_failures() {
        let credits = json!({
            "kind": "credits",
            "balance": "42.50",
            "used": null,
            "plan": "pro"
        });
        let usage_ready = json!({
            "kind": "usage",
            "source": "ai_gateway",
            "status": "ready",
            "fetched_at_ms": 1_800_000_000_000u64,
            "plan": "pro",
            "budget": {
                "limit": 100.0,
                "spent": 25.5,
                "used_percent": 25.5,
                "resets_at_ms": 1_800_100_000_000u64
            },
            "totals": { "spend": 12.5 }
        });
        let both = account_limits_with_credits(Some(&usage_ready), Some(&credits));
        assert_eq!(both.status, "available");
        assert_eq!(both.observed_at_ms, 1_800_000_000_000);
        let bucket = &both.limits[0];
        assert_eq!(bucket.id, "fx-ai-gateway");
        assert_eq!(bucket.plan_type.as_deref(), Some("pro"));
        let c = bucket.credits.as_ref().unwrap();
        assert_eq!(c.has_credits, Some(true));
        assert_eq!(c.balance.as_deref(), Some("42.50"));
        assert_eq!(c.currency, None);
        let monthly = bucket.individual_limit.as_ref().unwrap();
        assert_eq!(monthly.used.as_deref(), Some("25.5"));
        assert_eq!(monthly.limit.as_deref(), Some("100"));
        assert_eq!(monthly.remaining_percent, Some(74.5));
        assert_eq!(monthly.resets_at_ms, Some(1_800_100_000_000));

        // Credits succeed even when `fx usage --json` failed or exited nonzero.
        let usage_failed = json!({
            "kind": "usage",
            "source": "ai_gateway",
            "status": "failed",
            "reason": "bad_response",
            "budget": null
        });
        let credits_only = account_limits_with_credits(Some(&usage_failed), Some(&credits));
        assert_eq!(credits_only.status, "available");
        assert_eq!(
            credits_only.limits[0]
                .credits
                .as_ref()
                .unwrap()
                .balance
                .as_deref(),
            Some("42.50")
        );
        assert!(credits_only.limits[0].individual_limit.is_none());

        // Signed out without valid credits -> not_authenticated.
        let unauthed = account_limits_with_credits(
            Some(&json!({
                "kind": "usage",
                "source": "ai_gateway",
                "status": "unavailable",
                "reason": "no_gateway_sign_in"
            })),
            Some(&json!({"kind": "credits", "error": "Missing Authorization header"})),
        );
        assert_eq!(unauthed.status, "unavailable");
        assert_eq!(unauthed.reason, Some("not_authenticated"));

        // Period totals alone never fabricate account limits.
        let totals_only = account_limits_with_credits(
            Some(&json!({
                "kind": "usage",
                "source": "ai_gateway",
                "status": "ready",
                "budget": null,
                "totals": { "spend": 1.25 }
            })),
            None,
        );
        assert_eq!(totals_only.status, "unavailable");
        assert_eq!(totals_only.reason, Some("temporarily_unavailable"));
    }

    #[test]
    fn grok_usage_maps_allowance_prepaid_credits_and_on_demand() {
        let grok = json!({
            "kind": "usage",
            "source": "grok",
            "status": "ready",
            "fetched_at_ms": 1_800_000_000_000u64,
            "grok": {
                "plan_type": "grok_pro",
                "allowance": {
                    "used_percent": 30.0,
                    "window_seconds": 7200,
                    "resets_at_ms": 1_800_003_600_000u64
                },
                "credits": {
                    "has_credits": true,
                    "unlimited": false,
                    "prepaid_cents": 1550
                },
                "on_demand_used_cents": 205,
                "on_demand_cap_cents": 5000,
                "on_demand_resets_at_ms": 1_800_999_000_000u64,
                "spend_limit_reached": false
            }
        });
        let limits = account_limits(&grok);
        assert_eq!(limits.status, "available");
        assert_eq!(limits.ordinary_usage_allowed, None);
        let bucket = &limits.limits[0];
        assert_eq!(bucket.id, "fx-grok-0");
        assert_eq!(bucket.plan_type.as_deref(), Some("grok_pro"));
        assert_eq!(bucket.windows.len(), 1);
        assert_eq!(bucket.windows[0].remaining, Some(70.0));
        assert_eq!(bucket.windows[0].window_duration_minutes, Some(120));
        assert_eq!(bucket.windows[0].resets_at_ms, Some(1_800_003_600_000));
        assert_eq!(
            bucket.credits.as_ref().unwrap().balance.as_deref(),
            Some("15.50")
        );
        let on_demand = bucket.individual_limit.as_ref().unwrap();
        assert_eq!(on_demand.used.as_deref(), Some("2.05"));
        assert_eq!(on_demand.limit.as_deref(), Some("50.00"));
        assert_eq!(on_demand.remaining_percent, None);
        assert_eq!(on_demand.resets_at_ms, Some(1_800_999_000_000));
    }
}
