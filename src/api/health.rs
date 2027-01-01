use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use std::sync::Arc;

use crate::{app_state::ProviderEligibilityMode, AppState};

pub(crate) async fn health(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    Json(serde_json::json!({
        "status": "ok",
        "build": super::build_identity::build_identity(),
        "engine": "obscura-native (embedded)",
        "sessions_loaded": "sessions/<provider> (restored on demand)",
        "providers": provider_entries(&state),
        // Two versions can run side by side only while leases are on (#2319).
        "provider_leases": {
            "enabled": state.pool.leases().enabled(),
            "held": state.pool.leases().held(),
        },
    }))
}

/// Current state of every configured provider, as /health reports it.
fn provider_entries(state: &AppState) -> Vec<serde_json::Value> {
    // Dynamic routing weights (#2163, phase 1: reported, not yet used).
    let now = std::time::Instant::now();
    let availability: Vec<(String, f64)> = state
        .cfg
        .providers
        .iter()
        .filter(|p| p.enabled)
        .map(|p| {
            let cap = state
                .provider_guard
                .cap_status(&p.name, p.daily_request_cap);
            (
                p.name.clone(),
                crate::routing_weights::availability(
                    state.provider_eligible(&p.name, ProviderEligibilityMode::ReadOnly),
                    cap.map_or(0, |(today, _, _)| today),
                    cap.map(|(_, effective, _)| effective),
                ),
            )
        })
        .collect();
    let weights = state.router.routing_weights(&availability, now);
    let providers = state
        .cfg
        .providers
        .iter()
        .map(|p| {
            let session = state.provider_sessions.status(&p.name);
            let challenge_disabled_reason = state.provider_guard.provider_disabled_reason(&p.name);
            serde_json::json!({
                "name": p.name,
                "connection_method": if p.uses_oauth() { "chatgpt_oauth" } else { "browser_relay" },
                "enabled": p.enabled,
                "observation": state.router.observation_status(&p.name, std::time::Instant::now()),
                "routing_weight": weights.iter().find(|(name, _)| name == &p.name).map(|(_, weight)| weight),
                "translation_variants": state.router.translation().status(&p.name).into_iter().map(|(id, successes, failures)| serde_json::json!({"variant": id, "successes": successes, "failures": failures})).collect::<Vec<_>>(),
                "routable": state.provider_eligible(&p.name, ProviderEligibilityMode::ReadOnly),
                "priority": p.priority,
                "models": p.models,
                "session_state": session.state.as_str(),
                "successful_chat_observed": state.metrics.has_successful_chat(&p.name),
                "last_session_error": session.last_error,
                "challenge_disabled": challenge_disabled_reason.is_some(),
                "challenge_disabled_reason": challenge_disabled_reason,
                "cap": state.provider_guard.cap_status(&p.name, p.daily_request_cap).map(|(requests_today, effective_cap, learned_cap)| serde_json::json!({
                    "requests_today": requests_today,
                    "effective_cap": effective_cap,
                    "learned_cap": learned_cap,
                    "ceiling": p.cap_probe_ceiling.unwrap_or(p.daily_request_cap).max(p.daily_request_cap),
                })),
            })
        })
        .collect::<Vec<_>>();
    providers
}

#[derive(Debug, Default, serde::Deserialize)]
pub(crate) struct ProviderStatusQuery {
    provider: Option<String>,
}

/// `GET /v1/admin/provider-status`: each provider's current state, its last
/// issue in one line, and its performance in the last 10 minutes, hour and
/// day and over all retained history (`average`). Content-free: counts,
/// failure labels and timings from the audit, never prompts or replies.
/// `GET /v1/admin/scorecard`: answered conversations per 100, by window,
/// from the audit records (product review 2026-12-27). Content-free.
pub(crate) async fn scorecard(State(state): State<Arc<AppState>>) -> Response {
    let now_ms = chrono::Utc::now().timestamp_millis();
    let audit = state.audit.clone();
    match tokio::task::spawn_blocking(move || audit.scorecard(now_ms))
        .await
        .ok()
        .flatten()
    {
        Some(mut card) => {
            card["generated_at_ms"] = serde_json::json!(now_ms);
            axum::Json(card).into_response()
        }
        None => crate::api::api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "audit_unavailable",
            "the audit store is disabled or unreadable",
        ),
    }
}

pub(crate) async fn provider_status(
    State(state): State<Arc<AppState>>,
    axum::extract::Query(query): axum::extract::Query<ProviderStatusQuery>,
) -> Response {
    let now_ms = chrono::Utc::now().timestamp_millis();
    let audit = state.audit.clone();
    let report = tokio::task::spawn_blocking(move || audit.provider_report(now_ms))
        .await
        .ok()
        .flatten();
    let (performance, findings) = report.clone().unwrap_or_default();
    let audit = state.audit.clone();
    let tool_replies = tokio::task::spawn_blocking(move || audit.tool_reply_counts(now_ms))
        .await
        .unwrap_or_default();
    let providers: Vec<serde_json::Value> = provider_entries(&state)
        .into_iter()
        .filter(|entry| {
            query
                .provider
                .as_deref()
                .is_none_or(|wanted| entry["name"].as_str() == Some(wanted))
        })
        .map(|entry| {
            let name = entry["name"].as_str().unwrap_or_default().to_owned();
            let perf = performance.get(&name);
            let recent = findings.get(&name).cloned().unwrap_or_default();
            serde_json::json!({
                "name": name,
                "status": overall_status(&entry, perf),
                "last_issue": last_issue(&entry, perf, &recent, now_ms),
                "performance": perf.map(|p| &p["windows"]),
                "last_success_at_ms": perf.and_then(|p| p.get("last_success_at_ms")),
                "capabilities": capabilities(perf, tool_replies.get(&name).copied()),
                "recent_findings": recent,
                "state": entry,
            })
        })
        .collect();
    if providers.is_empty() && query.provider.is_some() {
        return crate::api::api_error(
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            "provider_not_found",
            "no configured provider has that name",
        );
    }
    Json(serde_json::json!({
        "generated_at_ms": now_ms,
        "audit_available": report.is_some(),
        "windows": crate::audit::PROVIDER_WINDOWS
            .iter()
            .map(|(name, _)| *name)
            .chain(["average"])
            .collect::<Vec<_>>(),
        "providers": providers,
    }))
    .into_response()
}

/// `disabled`, `unavailable` (not routable now), `degraded` (session not
/// ready, or under 80% success in the last hour over at least 3 decided
/// attempts) or `ok`.
/// Evidence-derived capability status per provider (product review
/// 2026-12-27): what the last day of real traffic shows, not what the
/// adapter claims. `text`: attempts that produced an answer; `client_tools`:
/// tool-enabled answers that called the client's tools.
fn capabilities(
    perf: Option<&serde_json::Value>,
    tool_replies: Option<(u64, u64)>,
) -> serde_json::Value {
    use crate::audit::provider_stats::capability_status;
    let day = perf.map(|p| &p["windows"]["last_1d"]);
    let succeeded = day.map_or(0, |d| d["succeeded"].as_u64().unwrap_or(0));
    let failed = day.map_or(0, |d| d["failed"].as_u64().unwrap_or(0));
    let text_samples = succeeded + failed;
    let (calls, tool_samples) = tool_replies.unwrap_or((0, 0));
    serde_json::json!({
        "window": "last_1d",
        "text": {
            "status": capability_status(text_samples, succeeded),
            "samples": text_samples,
            "good": succeeded,
        },
        "client_tools": {
            "status": capability_status(tool_samples, calls),
            "samples": tool_samples,
            "good": calls,
        },
    })
}

fn overall_status(entry: &serde_json::Value, perf: Option<&serde_json::Value>) -> &'static str {
    if entry["enabled"] != true {
        return "disabled";
    }
    if entry["routable"] != true {
        return "unavailable";
    }
    let hour = perf.map(|p| &p["windows"]["last_1h"]);
    let decided = hour.map_or(0, |h| {
        h["succeeded"].as_u64().unwrap_or(0) + h["failed"].as_u64().unwrap_or(0)
    });
    let rate = hour.and_then(|h| h["success_rate"].as_f64());
    let session_ready = matches!(entry["session_state"].as_str(), Some("ready" | "unknown"));
    if !session_ready || (decided >= 3 && rate.is_some_and(|r| r < 0.8)) {
        return "degraded";
    }
    "ok"
}

/// The provider's most relevant issue in one line: a current problem
/// (disabled after a challenge, session not ready) first, else the most
/// recent attempt failure or telemetry finding, marked resolved when a
/// success came after it. `null` when there is none.
fn last_issue(
    entry: &serde_json::Value,
    perf: Option<&serde_json::Value>,
    findings: &[serde_json::Value],
    now_ms: i64,
) -> serde_json::Value {
    use serde_json::json;
    if let Some(reason) = entry["challenge_disabled_reason"].as_str() {
        return json!({"source": "provider_disabled", "current": true, "summary": reason});
    }
    let session = entry["session_state"].as_str().unwrap_or("unknown");
    if !matches!(session, "ready" | "unknown") {
        let detail = entry["last_session_error"].as_str().unwrap_or("no detail");
        return json!({
            "source": "session",
            "current": true,
            "summary": format!("session {session}: {detail}"),
        });
    }
    let last_success = perf.and_then(|p| p["last_success_at_ms"].as_i64());
    let failure = perf.and_then(|p| p["last_failure"].as_object()).map(|f| {
        let at = f.get("at_ms").and_then(|v| v.as_i64()).unwrap_or(0);
        let text = |key: &str| f.get(key).and_then(|v| v.as_str()).unwrap_or("").to_owned();
        (
            at,
            "attempt_failure",
            format!(
                "{} at {} ({})",
                text("reason"),
                text("stage"),
                text("outcome")
            ),
        )
    });
    let finding = findings.first().map(|f| {
        let at = f["last_seen_ms"].as_i64().unwrap_or(0);
        let summary = f["signature"]
            .as_object()
            .map(|sig| {
                sig.iter()
                    .filter(|(key, _)| key.as_str() != "provider")
                    .map(|(key, value)| {
                        format!(
                            "{key}={}",
                            value
                                .as_str()
                                .map_or_else(|| value.to_string(), str::to_owned)
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        (at, "finding", summary)
    });
    let Some((at, source, summary)) = [failure, finding]
        .into_iter()
        .flatten()
        .max_by_key(|(at, _, _)| *at)
    else {
        return serde_json::Value::Null;
    };
    json!({
        "source": source,
        "current": false,
        "at_ms": at,
        "ago_seconds": (now_ms - at).max(0) / 1000,
        "summary": summary,
        "resolved": last_success.is_some_and(|s| s > at),
    })
}

pub(crate) fn readiness_response(
    enabled: usize,
    worker_alive: bool,
    worker_generation: u64,
) -> Response {
    if !worker_alive {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "status": "not_ready",
                "reason": "browser_worker_unavailable",
                "worker_generation": worker_generation,
            })),
        )
            .into_response();
    }
    if enabled == 0 {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "status": "not_ready",
                "reason": "no_enabled_provider",
                "worker_generation": worker_generation,
            })),
        )
            .into_response();
    }
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "status": "ready",
            "enabled_providers": enabled,
            "worker_generation": worker_generation,
        })),
    )
        .into_response()
}

pub(crate) async fn readiness(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let independent = state.cfg.providers.iter().any(|p| {
        p.enabled
            && p.uses_oauth()
            && state.provider_eligible(&p.name, ProviderEligibilityMode::ReadOnly)
    });
    if !state.pool.worker_alive() && !independent {
        return readiness_response(0, false, state.pool.worker_generation());
    }
    let routable = state
        .cfg
        .providers
        .iter()
        .filter(|p| state.provider_eligible(&p.name, ProviderEligibilityMode::ReadOnly))
        .count();
    readiness_response(routable, true, state.pool.worker_generation())
}

#[cfg(test)]
mod readiness_contract_tests {
    use super::*;

    #[test]
    fn readiness_requires_at_least_one_routable_provider() {
        let not_ready = readiness_response(0, true, 0);
        assert_eq!(not_ready.status(), StatusCode::SERVICE_UNAVAILABLE);

        let ready = readiness_response(1, true, 0);
        assert_eq!(ready.status(), StatusCode::OK);

        let worker_dead = readiness_response(1, false, 3);
        assert_eq!(worker_dead.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn readiness_reports_the_last_successfully_warmed_worker_generation() {
        let response = readiness_response(1, true, 7);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("readiness body should be readable");
        let body: serde_json::Value =
            serde_json::from_slice(&bytes).expect("readiness body should be JSON");
        assert_eq!(body["worker_generation"], 7);
    }

    #[tokio::test]
    async fn not_ready_reports_generation_while_worker_is_down() {
        let response = readiness_response(0, false, 4);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("readiness body should be readable");
        let body: serde_json::Value =
            serde_json::from_slice(&bytes).expect("readiness body should be JSON");
        assert_eq!(body["reason"], "browser_worker_unavailable");
        assert_eq!(body["worker_generation"], 4);
    }
}

#[cfg(test)]
mod provider_status_tests {
    use super::*;
    use serde_json::json;

    fn entry(session: &str) -> serde_json::Value {
        json!({"name": "gemini", "enabled": true, "routable": true, "session_state": session,
               "last_session_error": "provider request failed; retry may succeed",
               "challenge_disabled_reason": null})
    }

    fn perf(succeeded: u64, failed: u64, failure_at: i64, success_at: i64) -> serde_json::Value {
        let rate = succeeded as f64 / (succeeded + failed).max(1) as f64;
        json!({
            "windows": {"last_1h": {"succeeded": succeeded, "failed": failed, "success_rate": rate}},
            "last_success_at_ms": success_at,
            "last_failure": {"at_ms": failure_at, "stage": "json_completion", "reason": "timeout", "outcome": "ambiguous_delivery"},
        })
    }

    #[test]
    fn capabilities_follow_the_last_day_of_evidence() {
        let day = json!({"windows": {"last_1d": {"succeeded": 9, "failed": 1}}});
        let caps = capabilities(Some(&day), Some((1, 6)));
        assert_eq!(caps["text"]["status"], "verified");
        assert_eq!(caps["text"]["samples"], 10);
        assert_eq!(caps["client_tools"]["status"], "degraded");
        assert_eq!(caps["client_tools"]["good"], 1);
        let none = capabilities(None, None);
        assert_eq!(none["text"]["status"], "unknown");
        assert_eq!(none["client_tools"]["status"], "unknown");
    }

    #[test]
    fn status_reflects_state_and_the_last_hour() {
        assert_eq!(
            overall_status(&entry("ready"), Some(&perf(9, 1, 0, 0))),
            "ok"
        );
        assert_eq!(
            overall_status(&entry("ready"), Some(&perf(2, 2, 0, 0))),
            "degraded"
        );
        // Too few decided attempts to judge.
        assert_eq!(
            overall_status(&entry("ready"), Some(&perf(0, 2, 0, 0))),
            "ok"
        );
        assert_eq!(overall_status(&entry("degraded"), None), "degraded");
        let mut off = entry("ready");
        off["routable"] = json!(false);
        assert_eq!(overall_status(&off, None), "unavailable");
        off["enabled"] = json!(false);
        assert_eq!(overall_status(&off, None), "disabled");
    }

    #[test]
    fn last_issue_prefers_current_problems_then_the_newest_event() {
        let now = 10_000_000;
        let issue = last_issue(&entry("degraded"), None, &[], now);
        assert_eq!(issue["source"], "session");
        assert_eq!(issue["current"], true);
        assert_eq!(
            issue["summary"],
            "session degraded: provider request failed; retry may succeed"
        );

        let mut blocked = entry("ready");
        blocked["challenge_disabled_reason"] = json!("manual verification required");
        assert_eq!(
            last_issue(&blocked, None, &[], now)["source"],
            "provider_disabled"
        );

        let p = perf(5, 1, now - 60_000, now - 1_000);
        let issue = last_issue(&entry("ready"), Some(&p), &[], now);
        assert_eq!(issue["source"], "attempt_failure");
        assert_eq!(
            issue["summary"],
            "timeout at json_completion (ambiguous_delivery)"
        );
        assert_eq!(issue["ago_seconds"], 60);
        assert_eq!(issue["resolved"], true);

        let finding = json!({"signature": {"detector": "provider_session_unusable", "provider": "gemini", "state": "degraded"},
                             "occurrences": 2, "last_seen_ms": now - 5_000});
        let issue = last_issue(&entry("ready"), Some(&p), &[finding], now);
        assert_eq!(issue["source"], "finding");
        assert_eq!(
            issue["summary"],
            "detector=provider_session_unusable, state=degraded"
        );
        assert_eq!(issue["resolved"], true);

        assert_eq!(
            last_issue(&entry("ready"), None, &[], now),
            serde_json::Value::Null
        );
    }
}
