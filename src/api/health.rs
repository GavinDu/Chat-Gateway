use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use std::sync::Arc;

use crate::{app_state::ProviderEligibilityMode, AppState};

pub(crate) async fn health(State(state): State<Arc<AppState>>) -> impl IntoResponse {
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
    Json(serde_json::json!({
        "status": "ok",
        "build": super::build_identity::build_identity(),
        "engine": "obscura-native (embedded)",
        "sessions_loaded": "sessions/<provider> (restored on demand)",
        "providers": providers,
    }))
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
