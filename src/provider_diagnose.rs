//! Isolated follow-up that asks a provider to explain its own error text.
//!
//! When a provider returns a failure notice instead of an answer, the client
//! request fails over as usual. After that request has finished routing, the
//! gateway may open a separate conversation on the same provider and send
//! `explain the {error}`. The explanation is stored only in the audit. It
//! never enters the client's conversation, memory, or response.

use crate::{
    app_state::AppState,
    chat_backend::{BackendRequest, GatewayErrorKind, ProviderId},
    provider_error_notice,
    provider_state::ProviderSessionState,
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

pub(crate) const REQUEST_KIND: &str = "provider_diagnose";
const AUDIT_PATH: &str = "/internal/provider-diagnose";

/// Per-gateway diagnose pacing. Separate from the client's request so a burst
/// of notices cannot open unbounded extra provider chats.
#[derive(Clone, Default)]
pub(crate) struct DiagnoseLimiter {
    inner: Arc<Mutex<LimiterState>>,
}

#[derive(Default)]
struct LimiterState {
    day: u64,
    counts: HashMap<String, u32>,
    last: HashMap<String, Instant>,
}

impl DiagnoseLimiter {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn admit(&self, provider: &str, daily_cap: u32, min_interval: Duration, now: Instant) -> bool {
        let Ok(mut state) = self.inner.lock() else {
            return false;
        };
        let day = utc_day();
        if state.day != day {
            state.day = day;
            state.counts.clear();
        }
        if state.counts.get(provider).copied().unwrap_or(0) >= daily_cap {
            return false;
        }
        if let Some(last) = state.last.get(provider) {
            if now.saturating_duration_since(*last) < min_interval {
                return false;
            }
        }
        *state.counts.entry(provider.to_owned()).or_default() += 1;
        state.last.insert(provider.to_owned(), now);
        true
    }
}

fn utc_day() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() / 86_400)
        .unwrap_or(0)
}

#[derive(Clone)]
pub(crate) struct DiagnoseJob {
    pub(crate) request_id: String,
    pub(crate) provider: String,
    pub(crate) provider_model: String,
    pub(crate) error_text: String,
}

/// Jobs collected while a client request is routed. Dropped after the handler
/// returns its response, so diagnose never delays the client's answer.
pub(crate) struct DiagnoseQueue {
    state: Arc<AppState>,
    jobs: Mutex<Vec<DiagnoseJob>>,
}

impl DiagnoseQueue {
    pub(crate) fn new(state: Arc<AppState>) -> Self {
        Self {
            state,
            jobs: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn consider(
        &self,
        request_id: &str,
        provider: &str,
        provider_model: &str,
        content: &str,
        error_kind: Option<GatewayErrorKind>,
        error_message: Option<&str>,
    ) {
        let Some(error_text) =
            provider_error_notice::notice_from_attempt(provider, content, error_message)
        else {
            return;
        };
        self.state.audit.span(
            request_id,
            "provider_error_notice",
            Some(provider),
            None,
            serde_json::json!({
                "error_text": self.state.audit.content(&error_text),
                "diagnose": self.state.cfg.server.provider_diagnose.enabled,
            }),
        );
        if !asking_makes_sense(&self.state, provider, error_kind) {
            return;
        }
        if !self.state.cfg.server.provider_diagnose.enabled {
            return;
        }
        if let Ok(mut jobs) = self.jobs.lock() {
            jobs.push(DiagnoseJob {
                request_id: request_id.to_owned(),
                provider: provider.to_owned(),
                provider_model: provider_model.to_owned(),
                error_text,
            });
        }
    }
}

impl Drop for DiagnoseQueue {
    fn drop(&mut self) {
        let jobs = self.jobs.get_mut().map(std::mem::take).unwrap_or_default();
        if jobs.is_empty() {
            return;
        }
        let state = self.state.clone();
        tokio::spawn(async move {
            for job in jobs {
                run_diagnose(state.clone(), job).await;
            }
        });
    }
}

async fn admit_diagnose(
    state: &AppState,
    provider: &str,
    config: &crate::config::ProviderConfig,
) -> anyhow::Result<crate::browser::pool::ObscuraPermit> {
    if state.provider_sessions.status(provider).state == ProviderSessionState::NeedsLogin {
        anyhow::bail!("provider '{provider}' needs login");
    }
    if state
        .provider_guard
        .provider_disabled_reason(provider)
        .is_some()
    {
        anyhow::bail!("provider '{provider}' is paused");
    }
    let place = state.pool.leases().place(Instant::now());
    let provider_use = state.pool.join_for_chat(provider, &place).await?;
    state
        .provider_guard
        .wait_for_request_slot_probing(
            provider,
            config.min_request_interval_ms,
            config.daily_request_cap,
            config
                .cap_probe_ceiling
                .unwrap_or(config.daily_request_cap)
                .max(config.daily_request_cap),
        )
        .await?;
    state.pool.save_limits(provider);
    let permit = state.pool.acquire_joined(provider, provider_use).await?;
    place.served(provider);
    Ok(permit)
}

fn asking_makes_sense(
    state: &AppState,
    provider: &str,
    error_kind: Option<GatewayErrorKind>,
) -> bool {
    if matches!(
        error_kind,
        Some(
            GatewayErrorKind::SessionExpired
                | GatewayErrorKind::Challenge
                | GatewayErrorKind::SendNotReady
                | GatewayErrorKind::ProviderInputRejected
                | GatewayErrorKind::DeliveryUnknown
                | GatewayErrorKind::ProviderBusy
                | GatewayErrorKind::Timeout
        )
    ) {
        return false;
    }
    if state.provider_sessions.status(provider).state == ProviderSessionState::NeedsLogin {
        return false;
    }
    if state
        .provider_guard
        .provider_disabled_reason(provider)
        .is_some()
    {
        return false;
    }
    true
}

pub(crate) fn diagnose_prompt(template: &str, error_text: &str) -> String {
    if template.contains("{error message}") {
        template.replace("{error message}", error_text)
    } else if template.contains("{error}") {
        template.replace("{error}", error_text)
    } else {
        format!("explain the {error_text}")
    }
}

async fn run_diagnose(state: Arc<AppState>, job: DiagnoseJob) {
    let config = &state.cfg.server.provider_diagnose;
    if !config.enabled {
        return;
    }
    if !asking_makes_sense(&state, &job.provider, None) {
        return;
    }
    let min_interval = Duration::from_secs(config.min_interval_seconds);
    if !state.diagnose_limiter.admit(
        &job.provider,
        config.daily_cap,
        min_interval,
        Instant::now(),
    ) {
        tracing::info!(
            request_id = %job.request_id,
            provider = %job.provider,
            "provider diagnose skipped by daily cap or pacing"
        );
        return;
    }
    let Some(provider_config) = state.cfg.provider(&job.provider) else {
        return;
    };
    let prompt = diagnose_prompt(&config.prompt, &job.error_text);
    let diagnose_id = format!("diagnose-{}", uuid::Uuid::new_v4());
    let trace = state.audit.begin_internal(
        diagnose_id.clone(),
        AUDIT_PATH,
        REQUEST_KIND,
        prompt.as_bytes(),
        Some(&job.request_id),
    );
    if let Some(trace) = trace.as_ref() {
        state.audit.annotate_internal(trace, |annotation| {
            annotation.request_kind = Some(REQUEST_KIND.to_owned());
            annotation.model = Some(job.provider_model.clone());
            annotation.provider = Some(job.provider.clone());
            annotation.stream = Some(false);
        });
        state.audit.span_internal(
            trace,
            "attempt_dispatched",
            Some(&job.provider),
            serde_json::json!({
                "prompt": state.audit.content(&prompt),
                "parent_request_id": job.request_id,
                "request_kind": REQUEST_KIND,
            }),
        );
    }

    // The notice just cooled this provider down for client traffic. Diagnose
    // still needs that same account, so it skips the client cooldown while
    // still honouring login, challenge, pacing and the daily cap.
    let permit = match admit_diagnose(&state, &job.provider, provider_config).await {
        Ok(permit) => permit,
        Err(error) => {
            tracing::info!(
                request_id = %job.request_id,
                provider = %job.provider,
                error = %error,
                "provider diagnose could not admit the original provider"
            );
            finish_diagnose(
                &state,
                trace.as_ref(),
                false,
                "diagnose could not admit the provider",
            );
            return;
        }
    };

    let timeout = Duration::from_secs(provider_config.timeout_seconds.max(1));
    let idle = Duration::from_millis(provider_config.completion_idle_ms);
    let started = Instant::now();
    let Some(provider_id) = ProviderId::new(job.provider.clone()) else {
        drop(permit);
        finish_diagnose(&state, trace.as_ref(), false, "invalid provider identifier");
        return;
    };
    let stream = state
        .chat_service
        .observed_stream_with_timeout(
            BackendRequest {
                provider: provider_id,
                prompt: prompt.clone(),
                model: job.provider_model.clone(),
                has_history: false,
                thread_url: None,
            },
            timeout,
            None,
        )
        .await;
    let collected = match stream {
        Ok(stream) => {
            state
                .chat_service
                .collect_with_idle_timeout(stream.events, started, timeout, idle)
                .await
        }
        Err(error) => {
            drop(permit);
            if let Some(trace) = trace.as_ref() {
                state.audit.span_internal(
                    trace,
                    "attempt_failed",
                    Some(&job.provider),
                    serde_json::json!({
                        "stage": "backend_admission",
                        "reason": "provider_failure",
                        "provider_error": state.audit.content(&error.message),
                    }),
                );
            }
            finish_diagnose(&state, trace.as_ref(), false, &error.message);
            return;
        }
    };
    drop(permit);

    let explanation = collected.content;
    let ok = collected.error.is_none() && !explanation.trim().is_empty();
    if let Some(trace) = trace.as_ref() {
        if ok {
            state.audit.span_internal(
                trace,
                "provider_diagnose",
                Some(&job.provider),
                serde_json::json!({
                    "parent_request_id": job.request_id,
                    "error_text": state.audit.content(&job.error_text),
                    "explanation": state.audit.content(&explanation),
                    "request_kind": REQUEST_KIND,
                }),
            );
        } else {
            let message = collected
                .error
                .as_ref()
                .map(|error| error.message.as_str())
                .unwrap_or("empty diagnose reply");
            state.audit.span_internal(
                trace,
                "attempt_failed",
                Some(&job.provider),
                serde_json::json!({
                    "stage": "json_completion",
                    "reason": "provider_failure",
                    "provider_error": state.audit.content(message),
                }),
            );
        }
    }
    // Also attach the explanation to the original request when that record is
    // still open. The detached diagnose record is the durable copy.
    if ok {
        state.audit.span(
            &job.request_id,
            "provider_diagnose",
            Some(&job.provider),
            None,
            serde_json::json!({
                "diagnose_request_id": diagnose_id,
                "error_text": state.audit.content(&job.error_text),
                "explanation": state.audit.content(&explanation),
                "request_kind": REQUEST_KIND,
            }),
        );
    }
    finish_diagnose(
        &state,
        trace.as_ref(),
        ok,
        if ok { &explanation } else { "diagnose failed" },
    );
}

fn finish_diagnose(
    state: &AppState,
    trace: Option<&crate::audit::InternalTrace>,
    ok: bool,
    body: &str,
) {
    let Some(trace) = trace else {
        return;
    };
    state.audit.annotate_internal(trace, |annotation| {
        annotation.outcome = Some(if ok { "success" } else { "error" }.to_owned());
        annotation.request_kind = Some(REQUEST_KIND.to_owned());
    });
    state.audit.finish_internal(trace, ok, body.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnose_prompt_fills_in_the_error_text() {
        assert_eq!(
            diagnose_prompt("explain the {error}", "This response couldn't load"),
            "explain the This response couldn't load"
        );
        assert_eq!(
            diagnose_prompt("explain the {error message}", "rate limited"),
            "explain the rate limited"
        );
    }

    #[test]
    fn limiter_enforces_daily_cap_and_interval() {
        let limiter = DiagnoseLimiter::new();
        let now = Instant::now();
        assert!(limiter.admit("chatgpt", 1, Duration::from_secs(0), now));
        assert!(!limiter.admit("chatgpt", 1, Duration::from_secs(0), now));
        let limiter = DiagnoseLimiter::new();
        assert!(limiter.admit("chatgpt", 5, Duration::from_secs(30), now));
        assert!(!limiter.admit(
            "chatgpt",
            5,
            Duration::from_secs(30),
            now + Duration::from_secs(10)
        ));
        assert!(limiter.admit(
            "metaai",
            5,
            Duration::from_secs(30),
            now + Duration::from_secs(10)
        ));
    }
}
