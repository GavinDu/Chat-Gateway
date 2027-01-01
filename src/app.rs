use crate::{app_state::AppState, browser::pool::BrowserWorkerUnavailableError, embedded_login};
use std::{sync::Arc, time::Duration};

/// Stop accepting new connections on SIGINT/SIGTERM and let Axum drain
/// in-flight requests before the process exits.
pub(crate) async fn shutdown_signal(state: Arc<AppState>) {
    termination_signal().await;
    embedded_login::shutdown_all(&state.embedded_login).await;
    tracing::info!("shutdown signal received; draining in-flight HTTP requests");
}

/// Resolves on SIGINT or SIGTERM.
pub(crate) async fn termination_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};

        let mut terminate =
            signal(SignalKind::terminate()).expect("failed to install SIGTERM handler");
        tokio::select! {
            result = tokio::signal::ctrl_c() => {
                if let Err(error) = result {
                    tracing::warn!(%error, "failed to listen for Ctrl-C");
                }
            }
            _ = terminate.recv() => {}
        }
    }

    #[cfg(not(unix))]
    {
        if let Err(error) = tokio::signal::ctrl_c().await {
            tracing::warn!(%error, "failed to listen for Ctrl-C");
        }
    }
}

/// How long requests in flight may finish after SIGTERM. Installs that
/// replace a version raise it above the longest provider turn (#2318); keep
/// the container's stop timeout above this value.
pub(crate) fn drain_timeout() -> Duration {
    parse_drain_timeout(std::env::var("CHAT_GATEWAY_DRAIN_SECONDS").ok().as_deref())
}

fn parse_drain_timeout(value: Option<&str>) -> Duration {
    Duration::from_secs(
        value
            .and_then(|value| value.trim().parse().ok())
            .filter(|seconds| (1..=3600).contains(seconds))
            .unwrap_or(30),
    )
}

#[cfg(test)]
mod drain_timeout_tests {
    use super::parse_drain_timeout;

    #[test]
    fn only_a_bounded_number_of_seconds_changes_the_default() {
        for (value, seconds) in [
            (None, 30),
            (Some(""), 30),
            (Some("0"), 30),
            (Some("99999"), 30),
            (Some("x"), 30),
            (Some(" 330 "), 330),
        ] {
            assert_eq!(parse_drain_timeout(value).as_secs(), seconds);
        }
    }
}

pub(crate) async fn refresh_models(state: &Arc<AppState>) {
    for provider in &state.cfg.providers {
        if !provider.enabled {
            continue;
        }
        match state
            .chat_service
            .models(
                crate::chat_backend::ProviderId::new(&provider.name).expect("validated provider"),
            )
            .await
        {
            Ok(models) => {
                state
                    .models_cache
                    .write()
                    .await
                    .insert(provider.name.clone(), models);
            }
            Err(error) => {
                tracing::warn!(provider = %provider.name, "model discovery failed: {error}")
            }
        }
    }
}

/// Start the process-owned background jobs after application state is ready.
/// These tasks are deliberately centralized so startup wiring stays in main.
pub(crate) fn start_background_workers(state: &Arc<AppState>) {
    // Model discovery reads provider pickers without sending messages.
    if state.cfg.obscura.discover_models_on_startup {
        let state_for_models = state.clone();
        tokio::spawn(async move {
            refresh_models(&state_for_models).await;
        });
    }

    crate::chatgpt_oauth::start_monitor(state);

    // Reload the translation variants' past outcomes (#2164, P3), so a
    // restart does not reset what the A/B comparison has learned.
    let state_for_translation = state.clone();
    tokio::spawn(async move {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let audit = state_for_translation.audit.clone();
        let past = tokio::task::spawn_blocking(move || {
            audit.spans_named(
                crate::translation_policy::OUTCOME_SPAN,
                now_ms - crate::translation_policy::WARM_START_WINDOW_MS,
            )
        })
        .await
        .unwrap_or_default();
        let rows: Vec<(&str, &str, bool, i64)> = past
            .iter()
            // Outcomes credited by this process are already counted.
            .filter(|(_, _, at_ms)| *at_ms < now_ms)
            .filter_map(|(provider, attrs, at_ms)| {
                Some((
                    provider.as_deref()?,
                    attrs.get("variant")?.as_str()?,
                    attrs.get("success")?.as_bool()?,
                    *at_ms,
                ))
            })
            .collect();
        let loaded = state_for_translation
            .router
            .translation()
            .seed(rows, now_ms);
        tracing::info!(loaded, "translation: warm-started variant outcomes");
        // Which client tools models call (#2129), from the same window.
        let audit = state_for_translation.audit.clone();
        let replies = tokio::task::spawn_blocking(move || {
            audit.spans_named(
                crate::tool_calls::TOOL_REPLY_SPAN,
                now_ms - crate::translation_policy::WARM_START_WINDOW_MS,
            )
        })
        .await
        .unwrap_or_default();
        let past: Vec<(Vec<String>, i64)> = replies
            .iter()
            .filter(|(_, _, at_ms)| *at_ms < now_ms)
            .filter_map(|(_, attrs, at_ms)| {
                let names = attrs.get("names")?.as_array()?;
                Some((
                    names
                        .iter()
                        .filter_map(|name| name.as_str().map(str::to_owned))
                        .collect(),
                    *at_ms,
                ))
            })
            .collect();
        state_for_translation
            .router
            .tool_usage()
            .seed(&past, now_ms);
        tracing::info!(replies = past.len(), "tools: warm-started call counts");
        // Observed providers' failure streaks and pauses (#2202), so a
        // restart does not offer a provider that keeps failing to "auto".
        let audit = state_for_translation.audit.clone();
        let since_ms = now_ms - 24 * 60 * 60 * 1000;
        let mut outcomes = tokio::task::spawn_blocking(move || {
            let mut rows: Vec<(String, bool, i64)> = audit
                .spans_named("attempt_response", since_ms)
                .into_iter()
                .filter_map(|(provider, _, at_ms)| Some((provider?, true, at_ms)))
                .collect();
            rows.extend(
                audit
                    .spans_named("attempt_failed", since_ms)
                    .into_iter()
                    .filter_map(|(provider, attrs, at_ms)| {
                        let reason = attrs.get("reason")?.as_str()?;
                        crate::router::OBSERVATION_HEALTH_FAILURES
                            .contains(&reason)
                            .then_some((provider?, false, at_ms))
                    }),
            );
            rows
        })
        .await
        .unwrap_or_default();
        // Outcomes recorded by this process are already counted.
        outcomes.retain(|(_, _, at_ms)| *at_ms < now_ms);
        outcomes.sort_by_key(|(_, _, at_ms)| *at_ms);
        let loaded = state_for_translation.router.seed_observation_outcomes(
            outcomes
                .iter()
                .map(|(provider, success, at_ms)| (provider.as_str(), *success, *at_ms)),
            now_ms,
            std::time::Instant::now(),
        );
        tracing::info!(loaded, "observation: warm-started provider outcomes");
        // First-output times of the last week, so "auto" keeps its learned
        // first-output waits across a restart.
        let audit = state_for_translation.audit.clone();
        let since_ms = now_ms - 7 * 24 * 60 * 60 * 1000;
        let mut firsts = tokio::task::spawn_blocking(move || {
            audit
                .spans_named("reducer_finished", since_ms)
                .into_iter()
                .filter(|(_, attrs, _)| {
                    attrs.get("observed_terminal").and_then(|v| v.as_str()) == Some("Done")
                })
                .filter_map(|(provider, attrs, at_ms)| {
                    Some((provider?, attrs.get("first_observed_ms")?.as_u64()?, at_ms))
                })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        firsts.retain(|(_, _, at_ms)| *at_ms < now_ms);
        firsts.sort_by_key(|(_, _, at_ms)| *at_ms);
        let loaded = state_for_translation.router.first_output().seed(
            firsts
                .iter()
                .map(|(provider, elapsed_ms, _)| (provider.as_str(), *elapsed_ms)),
        );
        tracing::info!(loaded, "first output: warm-started provider latencies");
    });

    // Verify idle provider sessions on the browser worker. Each probe is
    // read-only and serialized by the provider page lock; stagger providers
    // to avoid synchronized browser work after startup.
    for provider in state
        .cfg
        .providers
        .iter()
        .filter(|provider| provider.enabled && !provider.uses_oauth())
    {
        let pool = state.pool.clone();
        let provider_sessions = state.provider_sessions.clone();
        let provider_name = provider.name.clone();
        let jitter_seconds = provider_session_probe_jitter_seconds(&provider_name);
        tokio::spawn(async move {
            // Probe once immediately at startup; subsequent checks remain staggered.
            loop {
                // Providers that have not been linked via the relay should not
                // generate recurring authentication warnings. A future import
                // is picked up by the next scheduled verification.
                match crate::session::load_session_file(&provider_name) {
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        tokio::time::sleep(Duration::from_secs(60 + jitter_seconds)).await;
                        continue;
                    }
                    Err(_) => {
                        tracing::warn!(
                            provider = %provider_name,
                            "periodic session verification skipped: stored session unavailable"
                        );
                        tokio::time::sleep(Duration::from_secs(60 + jitter_seconds)).await;
                        continue;
                    }
                }
                // Active providers publish only inside the actual worker's
                // generation-fenced probe. Deferred adapters keep legacy policy.
                let active = matches!(provider_name.as_str(), "chatgpt" | "metaai");
                match pool.verify_session(&provider_name).await {
                    Ok(true) if !active => provider_sessions.record_probe_success(&provider_name),
                    Ok(true) => {}
                    // A false result means the page is not warmed yet, not that
                    // the provider session is invalid. Leave routing state unchanged.
                    Ok(false) => {}
                    Err(error)
                        if error
                            .downcast_ref::<crate::browser::pool::ProviderSessionExpiredError>()
                            .is_some() =>
                    {
                        if !active {
                            provider_sessions.record_needs_login(&provider_name);
                        }
                        tracing::warn!(
                            provider = %provider_name,
                            "periodic provider session verification found login required"
                        );
                    }
                    Err(error)
                        if error
                            .downcast_ref::<BrowserWorkerUnavailableError>()
                            .is_some_and(|error| error.is_retryable()) =>
                    {
                        // A dead/restarting worker is not evidence of an expired provider
                        // session. Leave provider eligibility unchanged until the worker recovers.
                        tracing::debug!(
                            provider = %provider_name,
                            "browser worker unavailable during session verification"
                        );
                    }
                    Err(_error) => {
                        tracing::warn!(
                            provider = %provider_name,
                            "periodic provider session verification failed"
                        );
                        if !active {
                            provider_sessions.record_error(
                                &provider_name,
                                "periodic session verification failed",
                            );
                        }
                    }
                }
                tokio::time::sleep(Duration::from_secs(60 + jitter_seconds)).await;
            }
        });
    }

    // Telemetry detectors (#1971): compare the gateway's own metrics one
    // window apart and record content-free findings in the audit store.
    if state.audit.enabled() {
        let state = state.clone();
        tokio::spawn(async move {
            let window = Duration::from_secs(crate::telemetry_detectors::WINDOW_SECS);
            let mut earlier =
                crate::telemetry_detectors::Snapshot::parse(&crate::api::ops::metrics_text(&state));
            loop {
                tokio::time::sleep(window).await;
                let now = crate::telemetry_detectors::Snapshot::parse(
                    &crate::api::ops::metrics_text(&state),
                );
                for alert in crate::telemetry_detectors::evaluate(&earlier, &now) {
                    tracing::warn!(
                        signature = %alert.signature,
                        "telemetry detector raised a finding"
                    );
                    state.audit.raise_finding(alert.signature, alert.detail);
                }
                earlier = now;
            }
        });
    }

    // Retention is opt-in: a zero-day setting leaves conversation history untouched.
    let retention_days = state.cfg.memory.retention_days;
    if retention_days > 0 {
        let memory = state.memory.clone();
        let retention_seconds = i64::from(retention_days) * 86_400;
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(3600));
            loop {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs()
                    .min(i64::MAX as u64) as i64;
                let cutoff = now.saturating_sub(retention_seconds);
                match memory
                    .clone()
                    .purge_expired_conversations_blocking(cutoff)
                    .await
                {
                    Ok(deleted) if deleted > 0 => {
                        tracing::info!(deleted, retention_days, "purged expired conversations");
                    }
                    Ok(_) => {}
                    Err(error) => tracing::error!(%error, "conversation retention purge failed"),
                }
                interval.tick().await;
            }
        });
    }
}

fn provider_session_probe_jitter_seconds(provider_name: &str) -> u64 {
    provider_name
        .bytes()
        .fold(0u64, |sum, byte| sum + u64::from(byte))
        % 15
}

#[cfg(test)]
mod session_probe_jitter_tests {
    use super::provider_session_probe_jitter_seconds;

    #[test]
    fn provider_probe_jitter_is_deterministic_and_bounded() {
        for provider in ["chatgpt", "claude", "qwen", "metaai"] {
            let first = provider_session_probe_jitter_seconds(provider);
            assert_eq!(first, provider_session_probe_jitter_seconds(provider));
            assert!(first < 15);
        }
    }
}
