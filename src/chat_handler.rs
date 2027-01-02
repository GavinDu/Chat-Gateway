//! HTTP chat orchestration: provider routing, ownership, egress policy,
//! canonical response consumption and transactional turn persistence.
//!
//! This module retains the production implementation while progressively
//! moving backend-neutral decisions into `chat_service`. The public Axum
//! extractor stays in `main.rs` and is exercised by the existing real-router
//! scripted-backend tests.
use super::*;
use crate::api::ConversationMode;
use crate::chat_render::{
    completion_response_headers, json_completion_body, sse_completion_chunk, CompletionIdentity,
};
use crate::chat_request::{prepare_chat_request, PreparedChatRequest};
use crate::turn_outcome::TurnOutcome;

mod follow_up;
mod json;

/// Feed the tool-turn memory (#2214) on an agent tool turn: a nudged turn's
/// outcome, or an answer that already called a tool. Other turns say nothing
/// about the provider's tool loop and are not counted.
fn record_tool_turn(
    state: &AppState,
    provider: &str,
    tools: Option<&crate::tool_calls::ToolSet>,
    agent_tool_turn: bool,
    nudge_kept: Option<bool>,
    answer: &str,
) {
    let Some(tools) = tools.filter(|_| agent_tool_turn) else {
        return;
    };
    let now = Instant::now();
    match nudge_kept {
        Some(kept) => state.tool_turn_memory.record(provider, kept, now),
        None if matches!(
            tools.parse_reply(answer),
            crate::tool_calls::ToolReply::Calls { .. }
        ) =>
        {
            state.tool_turn_memory.record(provider, true, now)
        }
        None => {}
    }
}
mod streaming;
use json::json_provider_response;
use streaming::streamed_provider_response;

/// An observation offer (#2134) that is refunded unless the observed
/// provider was admitted for an attempt in this request.
struct ObservationOffer {
    router: crate::router::ProviderRouter,
    provider: String,
    admitted: bool,
    /// Added after every normal provider (#2140); counted only when admitted.
    last_resort: bool,
}

impl Drop for ObservationOffer {
    fn drop(&mut self) {
        if !self.admitted && !self.last_resort {
            self.router.refund_observation(&self.provider);
        }
    }
}

/// Owned SSE attempt state. Moving it outside the routing loop ensures the
/// provider permit is held by the stream and released on client cancellation.
struct StreamingAttempt {
    state: Arc<AppState>,
    owner_key_id: String,
    windowed: Vec<ChatMessage>,
    snapshot_marker: String,
    snapshot_identity: memory::AdmissionIdentity,
    provider: String,
    model: String,
    provider_model: String,
    conversation_id: String,
    request_id: String,
    idempotency_key: Option<String>,
    /// Rendered pool trail at dispatch (earlier skips + this admission).
    attempt_trail: Option<String>,
    /// Providers tried including this dispatched admission.
    attempt_count: usize,
    request_started: Instant,
    provider_started: Instant,
    completion_timeout: std::time::Duration,
    /// OpenAI-visible model identity. Equals the requested model except for
    /// `auto`, which resolves to the serving provider and its default alias
    /// so the client can see who actually served the request. Persistence
    /// keeps the-requested model; only wire rendering uses this.
    response_model: String,
    queue_ms: u64,
    prompt_tokens: u64,
    permit: browser::pool::ObscuraPermit,
    receiver:
        tokio::sync::mpsc::Receiver<Result<chat_backend::ChatEvent, chat_backend::GatewayError>>,
    thread_observation:
        Option<tokio::sync::oneshot::Receiver<chat_backend::RemoteThreadObservation>>,
    browser_setup: Option<tokio::sync::oneshot::Receiver<chat_backend::BrowserSetupTiming>>,
    first_chunk: chat_backend::ChatEvent,
    diagnostics: chat_service::AttemptDiagnostics,
    diagnostic_epoch: Option<uuid::Uuid>,
    /// Mid-response stall cutoff (provider completion_idle_ms); only arms
    /// after the first content so slow first bytes never trip it.
    idle_timeout: std::time::Duration,
    /// Configured follow-up for an answer that stops partway (#1951).
    follow_up: Option<follow_up::FollowUpPlan>,
    /// Client tools offered on this request (#1980).
    tools: Option<crate::tool_calls::ToolSet>,
    /// One corrective follow-up for a tool request (#1984).
    tool_nudge: Option<follow_up::FollowUpPlan>,
    /// Accepted request parameters the provider cannot apply.
    ignored_parameters: Vec<&'static str>,
    /// End the stream with OpenAI's usage chunk.
    include_usage: bool,
}

/// One non-streaming provider attempt. A failure before any content may be
/// retried on another candidate; a partial response is never committed.
struct JsonAttempt<'a> {
    request_kind: &'static str,
    state: &'a AppState,
    owner_key_id: &'a str,
    windowed: &'a [ChatMessage],
    snapshot_marker: &'a str,
    snapshot_identity: &'a memory::AdmissionIdentity,
    provider: &'a str,
    model: &'a str,
    provider_model: &'a str,
    conversation_id: &'a str,
    request_id: &'a str,
    idempotency_key: Option<&'a str>,
    request_started: Instant,
    provider_started: Instant,
    completion_timeout: std::time::Duration,
    /// OpenAI-visible model identity (see StreamingAttempt).
    response_model: String,
    queue_ms: u64,
    prompt_tokens: u64,
    receiver:
        tokio::sync::mpsc::Receiver<Result<chat_backend::ChatEvent, chat_backend::GatewayError>>,
    thread_observation:
        Option<tokio::sync::oneshot::Receiver<chat_backend::RemoteThreadObservation>>,
    browser_setup: Option<tokio::sync::oneshot::Receiver<chat_backend::BrowserSetupTiming>>,
    diagnostics: chat_service::AttemptDiagnostics,
    diagnostic_epoch: Option<uuid::Uuid>,
    /// Mid-response stall cutoff (provider completion_idle_ms); only arms
    /// after the first content so slow first bytes never trip it.
    idle_timeout: std::time::Duration,
    /// Configured follow-up for an answer that stops partway (#1951).
    follow_up: Option<follow_up::FollowUpPlan>,
    /// Client tools offered on this request (#1980).
    tools: Option<crate::tool_calls::ToolSet>,
    /// One corrective follow-up for a tool request (#1984).
    tool_nudge: Option<follow_up::FollowUpPlan>,
    /// Accepted request parameters the provider cannot apply.
    ignored_parameters: Vec<&'static str>,
    /// Isolated diagnose jobs for provider failure notices.
    diagnose_queue: &'a crate::provider_diagnose::DiagnoseQueue,
}

/// Classify a finished answer once for both transports and audit it on tool
/// requests (#1995).
fn resolve_turn(
    tools: Option<&crate::tool_calls::ToolSet>,
    answer: String,
    provider_tool_calls: u32,
    diagnostics: &chat_service::AttemptDiagnostics,
    usage: &crate::tool_calls::ToolUsage,
) -> TurnOutcome {
    let declined = tools.is_some() && follow_up::declines_tools(&answer);
    let outcome = TurnOutcome::from_answer(tools, answer, provider_tool_calls);
    if let Some(tools) = tools {
        let (label, reason) = match &outcome {
            TurnOutcome::ClientToolCalls { .. } => ("calls", None),
            TurnOutcome::MalformedOutput { reason, .. } => ("invalid", Some(*reason)),
            _ if declined => ("declined", None),
            _ => ("text", None),
        };
        let repaired = matches!(
            &outcome,
            TurnOutcome::ClientToolCalls { repaired: true, .. }
        );
        let names: Vec<&str> = outcome
            .calls()
            .iter()
            .map(|call| call.name.as_str())
            .collect();
        usage.record(names.iter().copied());
        diagnostics.audit_tool_reply(tools.len(), label, &names, reason, repaired);
    }
    outcome
}

/// One provider's last outcome in the pool loop, for the human-readable
/// failover trail. Stage and reason use only fixed safe categories — never
/// upstream text, which can carry credentials or account data.
#[derive(Debug, Clone)]
struct PoolAttemptOutcome {
    provider: String,
    stage: &'static str,
    reason: &'static str,
    admitted: bool,
}

/// Record a pool outcome, keeping the most informative one per provider:
/// an admitted attempt is never overwritten by a later skip, so a provider
/// that failed and then cooled down still reports its real failure.
fn note_pool_attempt(
    outcomes: &mut Vec<PoolAttemptOutcome>,
    provider: &str,
    stage: &'static str,
    reason: &'static str,
    admitted: bool,
) {
    if let Some(existing) = outcomes.iter_mut().find(|o| o.provider == provider) {
        if admitted {
            *existing = PoolAttemptOutcome {
                provider: provider.to_owned(),
                stage,
                reason,
                admitted,
            };
        }
        return;
    }
    outcomes.push(PoolAttemptOutcome {
        provider: provider.to_owned(),
        stage,
        reason,
        admitted,
    });
}

/// Render the tried/skipped trail for the final error message, e.g.
/// `tried: metaai[timeout@json_completion]; skipped: chatgpt[needs_login@candidate_admission]`.
fn pool_attempt_trail(outcomes: &[PoolAttemptOutcome]) -> Option<String> {
    let mut tried = Vec::new();
    let mut skipped = Vec::new();
    for outcome in outcomes {
        let entry = format!("{}[{}@{}]", outcome.provider, outcome.reason, outcome.stage);
        if outcome.admitted {
            tried.push(entry);
        } else {
            skipped.push(entry);
        }
    }
    match (tried.is_empty(), skipped.is_empty()) {
        (true, true) => None,
        (false, true) => Some(format!("tried: {}", tried.join(", "))),
        (true, false) => Some(format!("skipped: {}", skipped.join(", "))),
        (false, false) => Some(format!(
            "tried: {}; skipped: {}",
            tried.join(", "),
            skipped.join(", ")
        )),
    }
}

/// One terminal gateway chat request: the join key between the
/// gateway-generated `x-request-id` and a client-supplied idempotency key,
/// plus the pool outcome trail and elapsed time. Retries sharing one
/// idempotency key group by `idempotency_key`; every attempt shares the
/// `request_id` only within one HTTP request.
struct ChatLifecycle<'a> {
    metrics: &'a crate::metrics::MetricsRegistry,
    audit: &'a crate::audit::AuditStore,
    request_id: &'a str,
    idempotency_key: Option<&'a str>,
    model: &'a str,
    stream: bool,
    outcome: &'a str,
    attempts: usize,
    trail: Option<&'a str>,
    total_ms: u64,
}

/// Shadow weights and the candidate order for this request. Numbers and
/// provider names only: no prompt, answer, cookie or token.
fn record_routing_decision(
    state: &AppState,
    request_id: &str,
    model: &str,
    candidates: &[String],
    prompt_bytes: usize,
) {
    let now = Instant::now();
    let availability: Vec<(String, f64)> = state
        .cfg
        .providers
        .iter()
        .filter(|provider| provider.enabled)
        .map(|provider| {
            let cap = state
                .provider_guard
                .cap_status(&provider.name, provider.daily_request_cap);
            (
                provider.name.clone(),
                crate::routing_weights::availability(
                    state.provider_eligible(
                        &provider.name,
                        crate::app_state::ProviderEligibilityMode::ReadOnly,
                    ),
                    cap.map_or(0, |(today, _, _)| today),
                    cap.map(|(_, effective, _)| effective),
                ),
            )
        })
        .collect();
    let weights = state
        .router
        .routing_weights(&availability, now)
        .into_iter()
        .map(|(provider, weight)| {
            serde_json::json!({
                "provider": provider,
                "weight": weight.weight,
                "stability": weight.stability,
                "performance": weight.performance,
                "balance": weight.balance,
                "traffic_share": weight.traffic_share,
                "availability": weight.availability,
                "samples": weight.samples,
                "latency_ms": weight.latency_ms,
            })
        })
        .collect::<Vec<_>>();
    state.audit.span(
        request_id,
        "routing_decision",
        None,
        None,
        serde_json::json!({
            "model": model,
            "pool_strategy": state.cfg.server.pool_strategy,
            "candidates": candidates,
            "prompt_bytes": prompt_bytes,
            "weights": weights,
        }),
    );
}

async fn record_browser_setup(
    audit: &crate::audit::AuditStore,
    request_id: &str,
    provider: &str,
    attempt_id: Option<&str>,
    setup: Option<tokio::sync::oneshot::Receiver<chat_backend::BrowserSetupTiming>>,
) {
    let Some(setup) = setup else {
        return;
    };
    let Ok(Ok(timing)) = tokio::time::timeout(std::time::Duration::from_secs(2), setup).await
    else {
        return;
    };
    audit.span(
        request_id,
        "browser_setup",
        Some(provider),
        attempt_id,
        timing.audit_attrs(),
    );
}

fn record_first_content_timing(
    audit: &crate::audit::AuditStore,
    request_id: &str,
    provider: &str,
    request_ttft_ms: u64,
    provider_ttft_ms: u64,
    transport: &'static str,
) {
    audit.span(
        request_id,
        "first_content_timing",
        Some(provider),
        None,
        serde_json::json!({
            "request_ttft_ms": request_ttft_ms,
            "provider_ttft_ms": provider_ttft_ms,
            "gateway_before_provider_ms": request_ttft_ms.saturating_sub(provider_ttft_ms),
            "transport": transport,
        }),
    );
}

fn log_chat_lifecycle(lifecycle: ChatLifecycle<'_>) {
    lifecycle.metrics.record_chat_lifecycle(lifecycle.outcome);
    lifecycle
        .audit
        .annotate(lifecycle.request_id, |annotation| {
            annotation.model = Some(lifecycle.model.to_owned());
            annotation.stream = Some(lifecycle.stream);
            annotation.outcome = Some(lifecycle.outcome.to_owned());
            annotation.attempts = Some(lifecycle.attempts);
            annotation.trail = lifecycle.trail.map(str::to_owned);
        });
    tracing::info!(
        request_id = lifecycle.request_id,
        idempotency_key = ?lifecycle.idempotency_key,
        model = lifecycle.model,
        stream = lifecycle.stream,
        outcome = lifecycle.outcome,
        attempts = lifecycle.attempts,
        trail = ?lifecycle.trail,
        total_ms = lifecycle.total_ms,
        "chat request lifecycle completed"
    );
}

// Stable fixed labels only: never put untrusted browser/provider error text
// in request-correlated logs, even if an upstream response contains secrets.
fn safe_backend_reason(kind: Option<chat_backend::GatewayErrorKind>) -> &'static str {
    use chat_backend::GatewayErrorKind;
    match kind {
        Some(GatewayErrorKind::InvalidRequest) => "invalid_request",
        Some(GatewayErrorKind::ModelNotFound) => MODEL_NOT_FOUND_REASON,
        Some(GatewayErrorKind::ProviderBusy) => "provider_busy",
        Some(GatewayErrorKind::ProviderUsageLimited) => USAGE_LIMITED_REASON,
        Some(GatewayErrorKind::ProviderAccessDenied) => ACCESS_DENIED_REASON,
        Some(GatewayErrorKind::SessionExpired) => "session_expired",
        Some(GatewayErrorKind::Challenge) => "challenge",
        Some(GatewayErrorKind::Timeout) => TIMEOUT_REASON,
        Some(GatewayErrorKind::Memory) => "memory",
        Some(GatewayErrorKind::ProviderFailure) => "provider_failure",
        Some(GatewayErrorKind::ProviderAssetBlocked) => "asset_blocked",
        Some(GatewayErrorKind::ProviderDocumentDenied) => "document_denied",
        Some(GatewayErrorKind::ProviderInputRejected) => "input_rejected",
        Some(GatewayErrorKind::SendNotReady) => "send_disabled",
        Some(GatewayErrorKind::ProviderBlocked) => "provider_blocked",
        Some(GatewayErrorKind::UnsupportedOutput) => "unsupported_output",
        Some(GatewayErrorKind::ProviderRefused) => "provider_refused",
        Some(GatewayErrorKind::DeliveryUnknown) => DELIVERY_UNKNOWN_REASON,
        Some(GatewayErrorKind::BackendUnavailable) => "backend_unavailable",
        None => "unclassified",
    }
}

fn seconds_until_next_utc_midnight(now_unix_secs: u64) -> u64 {
    86_400 - now_unix_secs % 86_400
}

fn pool_fully_capped(
    candidates: &[String],
    capped: &[String],
    rejected: impl Fn(&str) -> bool,
) -> bool {
    !capped.is_empty()
        && candidates
            .iter()
            .all(|name| capped.contains(name) || rejected(name))
}

/// Safe reason label of a provider that declined the request.
const REFUSED_REASON: &str = "provider_refused";
/// Safe reason label of a provider whose composer would not hold this prompt.
const INPUT_REJECTED_REASON: &str = "input_rejected";
/// Safe reason label of a prompt over a provider's configured input limit
/// that could not be fitted. The prompt is fixed for the request, so waiting
/// cannot change it.
const PROMPT_TOO_LONG_REASON: &str = "prompt_too_long";
/// Safe reason labels of an account sign-in (OAuth) request that the account
/// itself does not allow. Sending it again cannot help.
const USAGE_LIMITED_REASON: &str = "usage_limited";
const ACCESS_DENIED_REASON: &str = "access_denied";
const MODEL_NOT_FOUND_REASON: &str = "model_not_found";
/// Safe reason label of a provider attempt that ran out of time.
const TIMEOUT_REASON: &str = "timeout";
/// Safe reason label of a send whose delivery could not be confirmed.
const DELIVERY_UNKNOWN_REASON: &str = "delivery_unknown";

/// Request-scoped provider outcomes that a retry of the SAME request cannot
/// change: an explicit refusal, or a composer that would not hold this exact
/// prompt (live: ChatGPT drops a 15 KB OpenCode build-agent prompt every
/// time). Provider health is tracked separately; this only stops the pool
/// from re-sending one request to a provider that already rejected it.
#[derive(Default)]
struct RequestRejections {
    refused: std::collections::HashSet<String>,
    rejected: std::collections::HashSet<String>,
    /// A send may have reached a provider: the request must end now.
    delivery_unknown: bool,
    /// A send may have reached a provider that allows failover after an
    /// unconfirmed send: the pool moves on, and if nothing answers the
    /// request still ends as delivery unknown.
    unconfirmed: bool,
}

impl RequestRejections {
    fn note(&mut self, provider: &str, reason: &str) {
        if reason == REFUSED_REASON {
            self.refused.insert(provider.to_owned());
            self.rejected.insert(provider.to_owned());
        } else if [
            INPUT_REJECTED_REASON,
            PROMPT_TOO_LONG_REASON,
            USAGE_LIMITED_REASON,
            ACCESS_DENIED_REASON,
            MODEL_NOT_FOUND_REASON,
        ]
        .contains(&reason)
        {
            self.rejected.insert(provider.to_owned());
        } else if reason == DELIVERY_UNKNOWN_REASON {
            self.delivery_unknown = true;
        }
    }

    /// Record a failure of an attempt the backend already admitted. By then
    /// the prompt may be with the provider: a timeout there (no first
    /// content, or an unfinished answer) is a possibly delivered send, so it
    /// ends the request like an unconfirmed send (#1880). Re-sending it would
    /// put the prompt into the provider conversation twice and repeat any
    /// connector side effects. Admission-stage timeouts never reach a
    /// provider page and keep using [`Self::note`].
    ///
    /// With `may_fail_over` (model "auto" and the provider's
    /// `failover_after_unconfirmed`), an unconfirmed send only rejects that
    /// provider for this request, so the next one is tried.
    fn note_after_admission(&mut self, provider: &str, reason: &str, may_fail_over: bool) {
        let unconfirmed = reason == TIMEOUT_REASON || reason == DELIVERY_UNKNOWN_REASON;
        if unconfirmed && may_fail_over {
            self.rejected.insert(provider.to_owned());
            self.unconfirmed = true;
        } else if reason == TIMEOUT_REASON {
            self.delivery_unknown = true;
        } else {
            self.note(provider, reason);
        }
    }

    /// The request ends as delivery unknown when nothing answered it.
    fn ends_unconfirmed(&self) -> bool {
        self.delivery_unknown || self.unconfirmed
    }

    fn contains(&self, provider: &str) -> bool {
        self.rejected.contains(provider)
    }

    /// Every candidate already rejected this request: waiting cannot help.
    fn covers_all(&self, candidates: &[String]) -> bool {
        !candidates.is_empty() && candidates.iter().all(|name| self.contains(name))
    }

    /// A provider declined the request and no other candidate produced a
    /// real attempt that a retry could repeat: each one either rejected this
    /// request too or was never admitted (cooling down, needs login). A 5xx
    /// here made OpenCode re-send the refused prompt every ~30 s for minutes
    /// (live: 9 retries, each refused by Meta AI while ChatGPT cooled down).
    fn refusal_is_final(&self, candidates: &[String], attempted: &[PoolAttemptOutcome]) -> bool {
        !self.refused.is_empty()
            && candidates.iter().all(|name| {
                self.contains(name)
                    || attempted
                        .iter()
                        .find(|outcome| &outcome.provider == name)
                        .is_none_or(|outcome| !outcome.admitted)
            })
    }
}

/// HTTP 400 for a request a provider declined while no other provider could
/// take it. The trail holds only provider names and fixed reason labels,
/// never upstream text.
fn all_providers_refused_response(
    trail: Option<&str>,
    reference: Option<&str>,
    tools_offered: bool,
) -> Response {
    let mut message = String::from(
        "a provider declined to answer this request (for example a safety filter) and no other \
         provider could take it; rephrase or shorten the request, or remove instructions the \
         provider may reject",
    );
    if tools_offered {
        message.push_str(
            "; the request offered tools, which not every provider accepts: ordinary chat without \
             tools may still work (see x_gateway_capabilities in /v1/models)",
        );
    }
    if let Some(trail) = trail {
        message.push_str(" (");
        message.push_str(trail);
        message.push(')');
    }
    if let Some(reference) = reference {
        message.push_str(" [ref ");
        message.push_str(reference);
        message.push(']');
    }
    crate::api::api_error(
        StatusCode::BAD_REQUEST,
        "invalid_request_error",
        REFUSED_REASON,
        message,
    )
}

/// The exact cause when the only candidate is ChatGPT account sign-in: the
/// user can act on it (sign in, review usage or access, pick a model), so it
/// is not hidden behind the generic pool error.
fn account_error(
    state: &AppState,
    candidates: &[String],
    attempted: &[PoolAttemptOutcome],
) -> Option<chat_backend::GatewayError> {
    use chat_backend::GatewayErrorKind as Kind;
    let [provider] = candidates else { return None };
    if !state.cfg.provider(provider)?.uses_oauth() {
        return None;
    }
    let kind = match attempted.last()?.reason {
        USAGE_LIMITED_REASON => Kind::ProviderUsageLimited,
        ACCESS_DENIED_REASON => Kind::ProviderAccessDenied,
        MODEL_NOT_FOUND_REASON => Kind::ModelNotFound,
        "session_expired" | "needs_login" => Kind::SessionExpired,
        _ => return None,
    };
    Some(chat_backend::GatewayError::typed(
        kind,
        "ChatGPT account request failed",
        false,
    ))
}

/// Persistence failures can carry SQLite statements, owner filesystem paths
/// and wrapped credentials. The structured log boundary deliberately ignores
/// the raw anyhow error while retaining one fixed failure category.
fn persistence_failure_log_category(_error: &anyhow::Error) -> &'static str {
    "memory_persistence_failed"
}

/// One failed provider attempt, grouped so the failure logger stays under
/// the argument-count lint as lifecycle fields grow.
/// Failures that make a provider a worse first choice (#2163). Request
/// problems (invalid input, unknown model) and a busy provider (an
/// availability matter, handled by admission) say nothing about it.
fn counts_against_routing_weight(kind: Option<chat_backend::GatewayErrorKind>) -> bool {
    use chat_backend::GatewayErrorKind as K;
    !matches!(
        kind,
        Some(
            K::InvalidRequest
                | K::ModelNotFound
                | K::Memory
                | K::ProviderBusy
                | K::ProviderInputRejected
        )
    )
}

/// Share (1/N) of a provider's input limit its tool catalog may take (#2129).
const LIMITED_CATALOG_SHARE: usize = 4;

/// Credit the attempt's translation variant and record the credit, so the
/// learned preference survives a restart (#2164, P3).
fn credit_translation(
    router: &crate::router::ProviderRouter,
    audit: &crate::audit::AuditStore,
    request_id: &str,
    provider: &str,
    success: Option<bool>,
) {
    if let Some((variant, success)) = router.translation().outcome(request_id, provider, success) {
        audit.span(
            request_id,
            crate::translation_policy::OUTCOME_SPAN,
            Some(provider),
            None,
            serde_json::json!({"variant": variant.id(), "success": success}),
        );
    }
}

/// Failures a translation can cause (#2164); the rest (sign-in, blocks,
/// transport, busy) say nothing about the prompt and are not credited.
fn prompt_caused_failure(kind: Option<chat_backend::GatewayErrorKind>) -> bool {
    use chat_backend::GatewayErrorKind as K;
    matches!(
        kind,
        Some(
            K::ProviderRefused
                | K::UnsupportedOutput
                | K::Timeout
                | K::DeliveryUnknown
                | K::ProviderInputRejected
                | K::ProviderDocumentDenied
        )
    )
}

struct AttemptFailure<'a> {
    provider_sessions: &'a crate::provider_state::ProviderSessionRegistry,
    audit: &'a crate::audit::AuditStore,
    /// Learns a provider's real cap from its usage-limit or block signal (#2060).
    provider_guard: &'a crate::provider_guard::ProviderGuard,
    /// Adapts an observed provider's budget (#2135).
    router: &'a crate::router::ProviderRouter,
    diagnostic_epoch: Option<uuid::Uuid>,
    request_id: &'a str,
    idempotency_key: Option<&'a str>,
    provider: &'a str,
    stage: &'static str,
    reason: &'static str,
    /// Typed cause; `None` when the provider was skipped, not tried.
    kind: Option<chat_backend::GatewayErrorKind>,
    provider_started: Instant,
}

/// Estimated tokens of every message the client sent (#2108).
fn client_prompt_tokens(messages: &[ChatMessage]) -> u64 {
    messages
        .iter()
        .map(|message| estimate_tokens(&message.content))
        .fold(0u64, u64::saturating_add)
}

/// The request id is gateway-generated by attach_request_id. Record only
/// the fixed provider, stage and category, never prompt/message/account data.
fn record_safe_attempt_failure(failure: AttemptFailure<'_>) {
    credit_translation(
        failure.router,
        failure.audit,
        failure.request_id,
        failure.provider,
        prompt_caused_failure(failure.kind).then_some(false),
    );
    if counts_against_routing_weight(failure.kind) {
        failure
            .router
            .record_routing_outcome(failure.provider, false, None, Instant::now());
    }
    // Provider-health failures slow an observed provider down (#2135);
    // refusals and input problems say nothing about its health.
    // The same reasons warm-start the state after a restart (#2202).
    if failure.kind.is_some()
        && crate::router::OBSERVATION_HEALTH_FAILURES.contains(&safe_backend_reason(failure.kind))
    {
        failure
            .router
            .record_observation_outcome(failure.provider, false, Instant::now());
    }
    // A block is a cooldown (#2082), not a daily cap (#2133).
    if matches!(
        failure.kind,
        Some(chat_backend::GatewayErrorKind::ProviderUsageLimited)
    ) {
        failure.provider_guard.record_limit_signal(failure.provider);
    }
    let duration_ms = failure
        .provider_started
        .elapsed()
        .as_millis()
        .min(u64::MAX as u128) as u64;
    let published = failure.provider_sessions.record_request_failure_in_epoch(
        failure.diagnostic_epoch,
        failure.provider,
        failure.request_id,
        failure.stage,
        failure.reason,
        duration_ms,
    );
    tracing::warn!(
        request_id = failure.request_id,
        idempotency_key = ?failure.idempotency_key,
        provider = failure.provider,
        stage = failure.stage,
        reason = failure.reason,
        duration_ms,
        diagnostic_epoch = ?failure.diagnostic_epoch,
        published,
        "provider attempt failed"
    );
    failure.audit.span(
        failure.request_id,
        "attempt_failed",
        Some(failure.provider),
        None,
        serde_json::json!({
            "stage": failure.stage,
            "reason": failure.reason,
            "outcome": failure.kind.map(|kind| {
                TurnOutcome::from_error(kind, failure.stage != "backend_admission").label()
            }),
            "duration_ms": duration_ms,
        }),
    );
}

#[cfg(test)]
mod safe_attempt_phase_tests {
    use super::{
        persistence_failure_log_category, pool_fully_capped, safe_backend_reason,
        seconds_until_next_utc_midnight, RequestRejections, DELIVERY_UNKNOWN_REASON,
        INPUT_REJECTED_REASON, PROMPT_TOO_LONG_REASON, REFUSED_REASON, TIMEOUT_REASON,
    };
    use crate::chat_backend::{GatewayError, GatewayErrorKind};
    use crate::memory::ChatMessage;

    #[test]
    fn usage_counts_every_message_the_client_sent() {
        let short = vec![ChatMessage {
            role: "user".to_owned(),
            content: "hi".to_owned(),
        }];
        let long: Vec<ChatMessage> = (0..20)
            .map(|_| ChatMessage {
                role: "tool".to_owned(),
                content: "x".repeat(4_000),
            })
            .collect();
        assert!(super::client_prompt_tokens(&long) >= 20 * super::client_prompt_tokens(&short));
        assert!(super::client_prompt_tokens(&long) >= 20_000);
    }

    #[test]
    fn seconds_until_next_utc_midnight_counts_to_the_next_day() {
        assert_eq!(seconds_until_next_utc_midnight(0), 86_400);
        assert_eq!(seconds_until_next_utc_midnight(86_399), 1);
        assert_eq!(seconds_until_next_utc_midnight(86_400 * 3 + 100), 86_300);
    }

    #[test]
    fn pool_fully_capped_needs_every_candidate_capped_or_rejected() {
        let candidates = vec!["a".to_string(), "b".to_string()];

        assert!(!pool_fully_capped(
            &candidates,
            &["a".to_string()],
            |name| name == "a",
        ));
        assert!(pool_fully_capped(
            &candidates,
            &["a".to_string()],
            |name| name == "b",
        ));
        assert!(!pool_fully_capped(&candidates, &[], |name| {
            name == "a" || name == "b"
        }));
        assert!(pool_fully_capped(
            &candidates,
            &["a".to_string(), "b".to_string()],
            |_| false,
        ));
    }

    #[test]
    fn persistence_log_category_never_copies_database_or_owner_error() {
        for source in [
            "sqlite error: /Users/owner/private/chat.db token=private",
            "SQL=INSERT INTO messages VALUES ('private user message')",
            "https://private.example/chat?cookie=secret",
        ] {
            let error = anyhow::anyhow!("{source}")
                .context("owner stored conversation encountered a private error");
            assert_eq!(
                persistence_failure_log_category(&error),
                "memory_persistence_failed"
            );
            assert!(!persistence_failure_log_category(&error).contains("private"));
            assert!(!persistence_failure_log_category(&error).contains("SQL"));
        }
    }

    #[test]
    fn only_post_admission_timeouts_end_the_request_as_delivery_unknown() {
        let mut admission = RequestRejections::default();
        admission.note("chatgpt", TIMEOUT_REASON);
        assert!(
            !admission.delivery_unknown,
            "admission never reached a page"
        );
        assert!(!admission.contains("chatgpt"));

        let mut admitted = RequestRejections::default();
        admitted.note_after_admission("chatgpt", TIMEOUT_REASON, false);
        assert!(admitted.delivery_unknown);

        let mut other = RequestRejections::default();
        other.note_after_admission("chatgpt", "backend_unavailable", false);
        assert!(!other.delivery_unknown);
        other.note_after_admission("chatgpt", INPUT_REJECTED_REASON, false);
        assert!(other.contains("chatgpt"));
    }

    #[test]
    fn an_unconfirmed_send_fails_over_only_where_allowed() {
        for reason in [TIMEOUT_REASON, DELIVERY_UNKNOWN_REASON] {
            let mut allowed = RequestRejections::default();
            allowed.note_after_admission("qwen", reason, true);
            assert!(!allowed.delivery_unknown, "{reason}: the pool moves on");
            assert!(allowed.contains("qwen"), "{reason}: never re-sent to qwen");
            assert!(
                allowed.ends_unconfirmed(),
                "{reason}: still 424 if nothing answers"
            );

            let mut stopped = RequestRejections::default();
            stopped.note_after_admission("chatgpt", reason, false);
            assert!(stopped.delivery_unknown, "{reason}: the request ends now");
        }
        let mut refused = RequestRejections::default();
        refused.note_after_admission("qwen", REFUSED_REASON, true);
        assert!(!refused.ends_unconfirmed());
    }

    #[test]
    fn prompt_too_long_rejects_the_provider_for_this_request() {
        let mut rejections = RequestRejections::default();
        rejections.note("gemini", PROMPT_TOO_LONG_REASON);
        assert!(rejections.contains("gemini"));
        assert!(rejections.refused.is_empty(), "not a provider refusal");
        assert!(!rejections.delivery_unknown, "nothing was sent");
        let candidates = vec!["gemini".to_owned(), "metaai".to_owned()];
        assert!(!rejections.covers_all(&candidates));
        rejections.note("metaai", "provider_refused");
        assert!(rejections.covers_all(&candidates));
    }

    #[test]
    fn typed_backend_labels_never_depend_on_untrusted_message() {
        let raw = "cookie=secret-session; authorization: bearer secret-token";
        let error = GatewayError::typed(GatewayErrorKind::ProviderDocumentDenied, raw, false);
        assert_eq!(safe_backend_reason(Some(error.kind)), "document_denied");
        let label = safe_backend_reason(Some(GatewayErrorKind::Timeout));
        assert_eq!(label, "timeout");
        assert_eq!(safe_backend_reason(None), "unclassified");
        for kind in [
            GatewayErrorKind::ProviderAssetBlocked,
            GatewayErrorKind::ProviderInputRejected,
            GatewayErrorKind::SessionExpired,
            GatewayErrorKind::Challenge,
            GatewayErrorKind::BackendUnavailable,
            GatewayErrorKind::ProviderBusy,
        ] {
            let category = safe_backend_reason(Some(kind));
            assert!(category.chars().all(|c| c.is_ascii_lowercase() || c == '_'));
            assert!(!category.contains(raw));
            assert!(!category.contains("secret"));
        }
    }
}

/// OpenAI-visible model identity: the requested model, except `auto`,
/// which resolves to the serving provider and its default alias so the
/// client can see who actually served the request. Headers already carry
/// the provider; the body echo is what clients (and retry logs) display.
fn serving_model(state: &AppState, provider: &str, req_model: &str) -> String {
    if req_model.trim().eq_ignore_ascii_case("auto") {
        let alias = state
            .cfg
            .provider(provider)
            .and_then(|config| config.models.first().cloned())
            .unwrap_or_else(|| "auto".to_owned());
        return format!("{provider}/{alias}");
    }
    req_model.to_owned()
}

pub(super) async fn run(
    state: Arc<AppState>,
    headers: HeaderMap,
    auth_context: Option<Extension<AuthKeyContext>>,
    body: Result<axum::body::Bytes, axum::extract::rejection::BytesRejection>,
) -> Response {
    let request_id = headers
        .get("x-request-id")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("unknown")
        .to_owned();
    let diagnose_queue = crate::provider_diagnose::DiagnoseQueue::new(state.clone());
    let idempotency_key = headers
        .get("x-idempotency-key")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let request_started = Instant::now();
    // OpenCode episode this request belongs to, if the step runner tagged it
    // (#2164): only such requests may get a challenger translation.
    let episode_id = headers
        .get("x-chat-gateway-episode-id")
        .and_then(|value| value.to_str().ok())
        .filter(|value| crate::audit::id_shaped(value))
        .map(str::to_owned);
    // Capture before any request-level await. A worker replacement may occur
    // while context or candidate admission is waiting; never retag that work.
    let diagnostic_epoch = state.provider_sessions.request_diagnostic_epoch();
    let PreparedChatRequest {
        req,
        owner_key_id,
        conversation_id,
    } = match prepare_chat_request(&headers, auth_context.as_ref(), body) {
        Ok(prepared) => prepared,
        Err(response) => {
            log_chat_lifecycle(ChatLifecycle {
                metrics: &state.metrics,
                audit: &state.audit,
                request_id: &request_id,
                idempotency_key: idempotency_key.as_deref(),
                model: "unknown",
                stream: false,
                outcome: "validation_error",
                attempts: 0,
                trail: None,
                total_ms: request_started.elapsed().as_millis().min(u64::MAX as u128) as u64,
            });
            return *response;
        }
    };

    let reported_kind = headers
        .get("x-chat-gateway-request-kind")
        .and_then(|value| value.to_str().ok());
    let request_kind = crate::metrics::chat_request_kind(reported_kind);
    // Only an agent turn is steered to tool use: a compaction, title or
    // generate request must keep its text answer even when the conversation
    // holds tool results (#1984).
    let agent_turn = matches!(request_kind, "primary" | "unspecified");
    state.metrics.record_chat_request(reported_kind, req.stream);
    let input_bytes: usize = req
        .messages
        .iter()
        .map(|message| message.content.len())
        .sum();
    tracing::info!(request_id = %request_id, idempotency_key = ?idempotency_key, request_kind, stream = req.stream, message_count = req.messages.len(), input_bytes, "chat request accepted");
    // Usage reports the conversation the client sent, not the windowed or
    // fitted prompt (#2108): a client that budgets its context from
    // prompt_tokens (OpenCode compaction) would otherwise never compact and
    // grow until the request size cap rejects it.
    let client_prompt_tokens = client_prompt_tokens(&req.messages);
    state.audit.annotate(&request_id, |annotation| {
        annotation.owner_key_id = Some(owner_key_id.clone());
        annotation.model = Some(req.model.clone());
        annotation.request_kind = Some(request_kind.to_owned());
        annotation.stream = Some(req.stream);
    });
    let log_lifecycle =
        |model: &str, stream: bool, outcome: &'static str, attempts: usize, trail: Option<&str>| {
            log_chat_lifecycle(ChatLifecycle {
                metrics: &state.metrics,
                audit: &state.audit,
                request_id: &request_id,
                idempotency_key: idempotency_key.as_deref(),
                model,
                stream,
                outcome,
                attempts,
                trail,
                total_ms: request_started.elapsed().as_millis().min(u64::MAX as u128) as u64,
            });
        };

    if let Some(selection) = req.tool_selection.filter(|selection| selection.reduced()) {
        state.audit.span(
            &request_id,
            "tool_selection",
            None,
            None,
            serde_json::json!({
                "offered": selection.offered,
                "not_allowed": selection.not_allowed,
                "over_budget": selection.over_budget,
                "parameter_notes_dropped": selection.notes_dropped,
            }),
        );
    }

    let canonical_only = req.conversation_mode == Some(ConversationMode::Canonical);
    let max_context_budget =
        chat_service::context_budget_for(request_kind, &req.messages, req.tool_set.is_some());
    let context_token_budget = match crate::conversation_harness::context_budget_for_request(
        max_context_budget,
        req.tool_set.as_ref(),
        &req.messages,
        canonical_only,
    ) {
        Ok(budget) => budget,
        Err(error) => {
            state.audit.span(
                &request_id,
                "context_budget_rejected",
                None,
                None,
                serde_json::json!({
                    "required_tokens": error.required_tokens,
                    "available_tokens": error.available_tokens,
                }),
            );
            log_lifecycle(&req.model, req.stream, "validation_error", 0, None);
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                "context_budget_exceeded",
                "the current request and required conversation instructions exceed the context limit; start a new session or send less in one turn",
            );
        }
    };
    let chat_service::PreparedChatContext {
        memory_egress_policy,
        personal_memory_items,
        context_token_budget,
        prompt,
        windowed,
        replay,
        has_history,
        dispatch_evidence,
        snapshot_identity,
    } = match chat_service::prepare_chat_context(
        &state,
        &owner_key_id,
        conversation_id.as_deref(),
        &req.messages,
        canonical_only,
        agent_turn && req.tool_set.is_some(),
        context_token_budget,
    )
    .await
    {
        Ok(prepared) => prepared,
        Err(response) => {
            log_lifecycle(&req.model, req.stream, "validation_error", 0, None);
            return *response;
        }
    };

    let snapshot_marker = dispatch_evidence.marker.clone();
    let (candidates, provider_model) = match chat_service::resolve_chat_candidates(
        &state,
        &owner_key_id,
        &req.model,
        conversation_id.as_deref(),
        auth_context.as_ref(),
    )
    .await
    {
        Ok(result) => result,
        Err(response) => {
            log_lifecycle(&req.model, req.stream, "validation_error", 0, None);
            return *response;
        }
    };

    // Refusal-aware routing (#1951): a provider that refused this
    // conversation or prompt shape recently is tried after the others.
    let refusal_keys = crate::refusal_memory::RefusalMemory::keys(
        &owner_key_id,
        conversation_id.as_deref(),
        &req.messages,
    );
    let mut candidates = candidates;
    // "auto" put an observed provider in the list only with an offer;
    // refund it unless that provider is actually admitted (#2134).
    let auto_model = req.model.trim().eq_ignore_ascii_case("auto");
    let mut observation_offer = if auto_model {
        candidates
            .iter()
            .find(|name| state.router.is_observed(name))
            .map(|name| ObservationOffer {
                router: state.router.clone(),
                provider: name.clone(),
                admitted: false,
                last_resort: false,
            })
    } else {
        None
    };
    // A conversation with stored history may continue in a provider thread
    // that receives only the new turn, so its full prompt size says nothing.
    // This runs before the refusal order, which outranks speed.
    if !has_history {
        // What is sent: the tool catalog and the gateway's instructions
        // count too (#2324).
        let prompt_bytes = prompt.len()
            + req.tool_set.as_ref().map_or(0, |tools| {
                crate::conversation_harness::instruction_bytes(tools, agent_turn)
            });
        let slow = crate::providers::prefer_for_prompt_size(prompt_bytes, &mut candidates);
        if !slow.is_empty() {
            state.audit.span(
                &request_id,
                "prompt_size_routing",
                None,
                None,
                serde_json::json!({ "demoted": slow, "prompt_bytes": prompt_bytes }),
            );
        }
    }
    let mut demoted = state.refusal_memory.demote(&refusal_keys, &mut candidates);
    // A provider whose nudged tool turns keep ending as text, or keep
    // stalling unconfirmed (#2217), would end the agent client's run; tool
    // requests try it after the others (#2214).
    if agent_turn && req.tool_set.is_some() {
        let failing = state
            .tool_turn_memory
            .demote(&mut candidates, Instant::now());
        if !failing.is_empty() {
            state.audit.span(
                &request_id,
                "tool_turn_routing",
                None,
                None,
                serde_json::json!({ "demoted": failing }),
            );
            tracing::info!(request_id = %request_id, demoted = ?failing, "providers whose tool turns keep ending as text are tried last (#2214)");
            demoted.extend(failing);
        }
    }
    if !demoted.is_empty() {
        state.audit.span(
            &request_id,
            "refusal_routing",
            None,
            None,
            serde_json::json!({ "demoted": demoted }),
        );
        tracing::info!(
            request_id = %request_id,
            idempotency_key = ?idempotency_key,
            demoted = ?demoted,
            "providers that recently refused this conversation are tried last"
        );
    }
    // Last resort (#2140): when "auto" offered no observed provider, put
    // one after every normal provider. It is deferred like a demoted
    // provider while a normal one is only busy, so it runs only when the
    // normal providers skip or decline this request.
    if observation_offer.is_none() && req.model.trim().eq_ignore_ascii_case("auto") {
        if let Some(name) = state
            .router
            .last_resort_observed(&candidates, Instant::now())
        {
            state.audit.span(
                &request_id,
                "observation_last_resort",
                None,
                None,
                serde_json::json!({ "provider": name }),
            );
            candidates.push(name.clone());
            demoted.push(name.clone());
            observation_offer = Some(ObservationOffer {
                router: state.router.clone(),
                provider: name,
                admitted: false,
                last_resort: true,
            });
        }
    }
    let remember_refusal = |provider: &str, reason: &str| {
        if reason == REFUSED_REASON {
            state.refusal_memory.remember(&refusal_keys, provider);
        }
    };

    // Content-free routing evidence (#2163 phase 1): the candidate order
    // that will actually be tried, and the shadow weight snapshot.
    record_routing_decision(
        &state,
        &request_id,
        &req.model,
        &candidates,
        prompt.len()
            + req.tool_set.as_ref().map_or(0, |tools| {
                crate::conversation_harness::instruction_bytes(tools, agent_turn)
            }),
    );

    let candidate_count = candidates.len();
    // Pool loop: when a full candidate pass admits nothing, wait for the
    // earliest recoverable provider instead of failing fast, up to the
    // configured availability budget. Candidates stay in rank order, so the
    // next pass retries the highest-rank recovered provider first and the
    // pool head fails back to it automatically.
    let availability_budget =
        std::time::Duration::from_secs(state.cfg.server.availability_wait_seconds);
    let availability_deadline = request_started + availability_budget;
    // Once a provider refused this request, wait longer for another
    // candidate's cooldown instead of failing the refused turn (#1951).
    let refusal_deadline = if state.cfg.server.availability_wait_seconds == 0 {
        availability_deadline
    } else {
        request_started
            + availability_budget.max(std::time::Duration::from_secs(
                state.cfg.server.refusal_wait_seconds,
            ))
    };
    // Only busy slots (held by in-flight requests, which will finish): queue
    // for them up to busy_wait_seconds instead of failing with 429.
    let busy_deadline = if state.cfg.server.availability_wait_seconds == 0 {
        availability_deadline
    } else {
        request_started
            + availability_budget.max(std::time::Duration::from_secs(
                state.cfg.server.busy_wait_seconds,
            ))
    };
    // Assigned at the top of every pool pass before any break; the loop
    // always executes its body at least once. `attempted` accumulates the
    // per-provider trail across passes (admissions win over later skips).
    let mut busy_count: usize;
    let mut capped: Vec<String>;
    let mut refusal_routing_wait_emitted = false;
    let mut last_err: Option<String>;
    let mut attempted: Vec<PoolAttemptOutcome> = Vec::new();
    // Providers that explicitly declined or could not take THIS request.
    // Both are deterministic for the same prompt, so without this the
    // availability loop re-sent it to the same provider every second until
    // the budget expired (live: 4 refusals in 30 s).
    let mut rejections = RequestRejections::default();
    let mut pool_all_capped = false;
    let place = state.pool.leases().place(request_started);
    let pool_all_busy = 'pool: loop {
        busy_count = 0;
        capped = Vec::new();
        last_err = None;
        let mut busy_non_demoted: Vec<String> = Vec::new();
        let mut deferred_demoted: Vec<String> = Vec::new();
        for provider_name in candidates.clone() {
            if rejections.contains(&provider_name) {
                continue;
            }
            // A provider composer truncates input over its limit (#2108).
            let limit = state
                .cfg
                .provider(&provider_name)
                .and_then(|config| config.prompt_char_limit());
            // Its tool catalog gets at most a share of that limit (#2129),
            // so the files a step just read still fit.
            let provider_tools = limit.and_then(|limit| {
                req.tool_set.as_ref()?.within_chars(
                    limit / LIMITED_CATALOG_SHARE,
                    &req.messages,
                    state.router.tool_usage(),
                )
            });
            // Refusal-routing wait (#2044): a non-demoted provider skipped
            // only because it is busy will free when its request ends, so
            // do not dispatch to a demoted provider in this pass. End the
            // pass so the existing wait logic queues for the busy slot.
            // Once the busy wait has nearly run out, fall back to the
            // demoted provider as before.
            if demoted.contains(&provider_name) && !busy_non_demoted.is_empty() {
                const ADMIT_BACKOFF: std::time::Duration = std::time::Duration::from_secs(1);
                let remaining = busy_deadline.saturating_duration_since(Instant::now());
                if remaining >= ADMIT_BACKOFF {
                    deferred_demoted.push(provider_name.clone());
                    // Count the deferred demoted provider as busy so this
                    // pass takes the busy-wait path below.
                    busy_count += 1;
                    continue;
                }
            }
            // Newer request IDs fence late failures from older same-provider work.
            // No upstream text or credential values are used for diagnostics.
            state.provider_sessions.begin_request_attempt_in_epoch(
                diagnostic_epoch,
                &provider_name,
                &request_id,
            );
            let translation = state.router.translation().assign(
                episode_id.as_deref(),
                &provider_name,
                Instant::now(),
            );
            let chat_service::CandidateAttempt {
                permit,
                queue_ms,
                prompt: provider_prompt,
                thread_url,
                timeout: provider_timeout,
                idle_timeout: provider_idle_timeout,
            } = match chat_service::prepare_candidate_attempt(
                chat_service::CandidateAttemptRequest {
                    state: &state,
                    provider: &provider_name,
                    owner_key_id: &owner_key_id,
                    conversation_id: conversation_id.as_deref(),
                    admission_identity: &snapshot_identity,
                    model: &req.model,
                    dispatch_evidence: &dispatch_evidence,
                    token_budget: context_token_budget,
                    replay_prompt: &prompt,
                    policy: &memory_egress_policy,
                    personal_memory_items: &personal_memory_items,
                    place: &place,
                    request_id: &request_id,
                },
            )
            .await
            {
                Ok(attempt) => {
                    if let Some(offer) = observation_offer.as_mut() {
                        if offer.provider == provider_name && !offer.admitted {
                            offer.admitted = true;
                            if offer.last_resort {
                                state
                                    .router
                                    .record_observation_offer(&provider_name, Instant::now());
                            }
                        }
                    }
                    // Fit the replay by omitting the oldest turns; when even
                    // the task and latest results do not fit, skip this
                    // provider without marking its session unhealthy.
                    if let Some((tools, dropped)) = &provider_tools {
                        state.audit.span(
                            &request_id,
                            "tool_catalog_fitted",
                            Some(&provider_name),
                            None,
                            serde_json::json!({
                                "offered": req.tool_set.as_ref().map_or(0, |set| set.len()),
                                "kept": tools.len(),
                                "dropped": dropped,
                                "catalog_chars": tools.protocol().len(),
                            }),
                        );
                    }
                    let offered_tools = provider_tools
                        .as_ref()
                        .map(|(tools, _)| tools)
                        .or(req.tool_set.as_ref());
                    let mut attempt = attempt.with_tool_protocol_variant(
                        offered_tools,
                        agent_turn,
                        translation.variant,
                    );
                    if let Some(limit) =
                        limit.filter(|limit| attempt.prompt.chars().count() > *limit)
                    {
                        let original_chars = attempt.prompt.chars().count();
                        let fitted = if canonical_only || attempt.thread_url.is_some() {
                            None
                        } else {
                            crate::tool_compaction::fit_with_compaction(
                                replay.as_deref().unwrap_or(&windowed),
                                limit,
                                |messages| {
                                    crate::tool_calls::with_protocol_variant(
                                        translation.variant,
                                        offered_tools,
                                        crate::context::render_prompt(messages),
                                        agent_turn,
                                    )
                                },
                            )
                        };
                        match fitted {
                            Some((prompt, manifest, compaction)) => {
                                if compaction.changed() {
                                    // Content-free: counts only (#2179).
                                    state.audit.span(
                                        &request_id,
                                        "tool_results_compacted",
                                        None,
                                        None,
                                        serde_json::json!({
                                            "provider": provider_name,
                                            "reads_superseded": compaction.reads_superseded,
                                            "read_chars_saved": compaction.read_chars_saved,
                                            "shell_results_compacted": compaction.shell_results_compacted,
                                            "shell_chars_saved": compaction.shell_chars_saved,
                                            "chars_saved": compaction.chars_saved(),
                                        }),
                                    );
                                }
                                state.audit.span(
                                    &request_id,
                                    "prompt_fitted",
                                    None,
                                    None,
                                    serde_json::json!({
                                        "provider": provider_name,
                                        "limit_chars": limit,
                                        "original_chars": original_chars,
                                        "fitted_chars": prompt.chars().count(),
                                        "omitted_messages": manifest.omitted(),
                                        // Context manifest: indices and
                                        // counts only, never content.
                                        "replayed_messages": manifest.messages,
                                        "omitted_ranges": manifest.omitted_ranges(),
                                        "shortened": manifest
                                            .shortened
                                            .iter()
                                            .map(|(index, role, cut)| serde_json::json!({
                                                "index": index,
                                                "role": role,
                                                "chars_cut": cut,
                                            }))
                                            .collect::<Vec<_>>(),
                                        "tasks_shortened": manifest.tasks_shortened(),
                                    }),
                                );
                                attempt.prompt = prompt;
                            }
                            None => {
                                state.audit.span(
                                    &request_id,
                                    "prompt_too_long",
                                    None,
                                    None,
                                    serde_json::json!({
                                        "provider": provider_name,
                                        "limit_chars": limit,
                                        "original_chars": original_chars,
                                    }),
                                );
                                // Deterministic for this prompt: without
                                // this the availability loop kept the
                                // provider "admissible" and re-took its
                                // pacing slot every pass until the refusal
                                // budget ran out (#1983).
                                rejections.note(&provider_name, PROMPT_TOO_LONG_REASON);
                                note_pool_attempt(
                                    &mut attempted,
                                    &provider_name,
                                    "candidate_admission",
                                    PROMPT_TOO_LONG_REASON,
                                    false,
                                );
                                last_err = Some(format!(
                                    "the prompt exceeds provider '{provider_name}' input limit of {limit} characters"
                                ));
                                continue;
                            }
                        }
                    }
                    attempt
                }
                Err(chat_service::CandidateAttemptError::Skip {
                    message,
                    busy,
                    daily_cap,
                }) => {
                    if daily_cap {
                        capped.push(provider_name.clone());
                    }
                    if busy {
                        busy_count += 1;
                        if !demoted.contains(&provider_name) {
                            busy_non_demoted.push(provider_name.clone());
                        }
                    }
                    // Distinguish a login-gated skip from a cooling-down one:
                    // the former can never recover by waiting.
                    let skip_reason = if busy {
                        "provider_busy"
                    } else if daily_cap {
                        "daily_cap"
                    } else if state.provider_sessions.status(&provider_name).state
                        == crate::provider_state::ProviderSessionState::NeedsLogin
                    {
                        "needs_login"
                    } else {
                        "candidate_skipped"
                    };
                    note_pool_attempt(
                        &mut attempted,
                        &provider_name,
                        "candidate_admission",
                        skip_reason,
                        false,
                    );
                    record_safe_attempt_failure(AttemptFailure {
                        provider_sessions: &state.provider_sessions,
                        audit: &state.audit,
                        provider_guard: &state.provider_guard,
                        router: &state.router,
                        diagnostic_epoch,
                        request_id: &request_id,
                        idempotency_key: idempotency_key.as_deref(),
                        provider: &provider_name,
                        stage: "candidate_admission",
                        reason: if busy {
                            "provider_busy"
                        } else if daily_cap {
                            "daily_cap"
                        } else {
                            "candidate_skipped"
                        },
                        kind: busy.then_some(chat_backend::GatewayErrorKind::ProviderBusy),
                        provider_started: request_started,
                    });
                    last_err = Some(message);
                    continue;
                }
                Err(chat_service::CandidateAttemptError::Fatal(response)) => {
                    log_lifecycle(
                        &req.model,
                        req.stream,
                        "error",
                        attempted.len() + 1,
                        pool_attempt_trail(&attempted).as_deref(),
                    );
                    return *response;
                }
            };
            // A claimed permit means this provider was genuinely tried
            // (backend admission may still fail after this point).

            let provider_started = Instant::now();
            let mut diagnostics = chat_service::AttemptDiagnostics::new(
                request_id.clone(),
                provider_name.clone(),
                provider_started,
                if req.stream {
                    chat_service::AttemptTransport::Sse
                } else {
                    chat_service::AttemptTransport::Json
                },
            )
            .with_diagnostic_epoch(diagnostic_epoch)
            .with_idempotency_key(idempotency_key.clone())
            .with_execution_receipt_required(
                state
                    .chat_service
                    .requires_execution_receipt(&provider_name),
            )
            .with_audit(state.audit.sink(&request_id));
            let offered_tools = provider_tools
                .as_ref()
                .map(|(tools, _)| tools)
                .or(req.tool_set.as_ref());
            let harness =
                crate::conversation_harness::diagnostics_for(translation.variant, offered_tools);
            state.router.translation().dispatched(
                &request_id,
                &provider_name,
                translation.variant,
                Instant::now(),
            );
            diagnostics.audit_dispatch(
                &provider_prompt,
                serde_json::json!({
                    "queue_ms": queue_ms,
                    "model": provider_model,
                    "continues_thread": has_history && thread_url.is_some(),
                    "timeout_ms": provider_timeout.as_millis().min(u64::MAX as u128) as u64,
                    "harness_version": harness.version,
                    "harness_contract_sha256": harness.contract_hash,
                    "harness_contract_bytes": harness.contract_bytes,
                    "tool_catalog_bytes": harness.tool_catalog_bytes,
                    "harness_instruction_bytes": harness.total_instruction_bytes,
                    "translation_variant": translation.variant.id(),
                    "variant_propensity": translation.propensity,
                }),
            );
            state.audit.annotate(&request_id, |annotation| {
                annotation.provider = Some(provider_name.clone());
            });
            let follow_up_base = if thread_url.is_some() {
                crate::tool_calls::with_protocol_variant(
                    translation.variant,
                    offered_tools,
                    prompt.clone(),
                    agent_turn,
                )
            } else {
                provider_prompt.clone()
            };
            let tool_nudge_plan = offered_tools.filter(|_| agent_turn).map(|tools| {
                follow_up::FollowUpPlan::tool_nudge(
                    follow_up_base.clone(),
                    &provider_model,
                    provider_timeout,
                    follow_up::continues_task(&req.messages),
                    follow_up::calls_in_task(tools, &req.messages),
                )
            });
            let follow_up_plan = follow_up::FollowUpPlan::for_attempt(
                &state,
                &provider_name,
                follow_up_base,
                &provider_model,
                provider_timeout,
            );
            let backend_admission_started = Instant::now();
            let backend_admission = state
                .chat_service
                .observed_stream_with_timeout(
                    BackendRequest {
                        provider: match ProviderId::new(provider_name.clone()) {
                            Some(provider) => provider,
                            None => {
                                last_err = Some(
                                    "provider router returned an invalid provider identifier"
                                        .to_owned(),
                                );
                                continue;
                            }
                        },
                        prompt: provider_prompt.clone(),
                        model: provider_model.clone(),
                        has_history: has_history && thread_url.is_some(),
                        thread_url,
                    },
                    provider_timeout,
                    diagnostics.correlation(),
                )
                .await;
            chat_service::record_chat_phase(
                &state,
                &request_id,
                &provider_name,
                "backend_admission",
                backend_admission_started
                    .elapsed()
                    .as_millis()
                    .min(u64::MAX as u128) as u64,
            );
            let chat_backend::ObservedChatStream {
                events: mut rx,
                thread_observation,
                worker_receipts,
                mut browser_setup,
            } = match backend_admission {
                Ok(stream) => stream,
                Err(e) => {
                    diagnostics.backend_admission_failed(&e);
                    chat_service::record_backend_admission_error(
                        &state.provider_sessions,
                        &state.metrics,
                        &mut diagnostics,
                        &e,
                        queue_ms,
                        provider_started,
                        request_started,
                    );
                    let admission_reason = safe_backend_reason(Some(e.kind));
                    rejections.note(&provider_name, admission_reason);
                    remember_refusal(&provider_name, admission_reason);
                    note_pool_attempt(
                        &mut attempted,
                        &provider_name,
                        "backend_admission",
                        admission_reason,
                        true,
                    );
                    record_safe_attempt_failure(AttemptFailure {
                        provider_sessions: &state.provider_sessions,
                        audit: &state.audit,
                        provider_guard: &state.provider_guard,
                        router: &state.router,
                        diagnostic_epoch,
                        request_id: &request_id,
                        idempotency_key: idempotency_key.as_deref(),
                        provider: &provider_name,
                        stage: "backend_admission",
                        reason: admission_reason,
                        kind: Some(e.kind),
                        provider_started,
                    });
                    last_err = Some(e.to_string());
                    continue;
                }
            };
            // Current OpenCode instructions are replayed from gateway history on
            // every turn; never certify or reuse an upstream thread for this mode.
            let thread_observation = if canonical_only {
                None
            } else {
                thread_observation
            };

            diagnostics.attach_worker_receipts(worker_receipts);
            diagnostics.backend_admitted();

            let mut first_stream_chunk: Option<chat_backend::ChatEvent> = None;
            if req.stream {
                // "auto" waits by the provider's own first-output times so a
                // failover still fits inside the client's timeout.
                let first_event_cap = if auto_model {
                    state
                        .router
                        .first_output()
                        .wait_seconds(&provider_name, state.cfg.server.first_event_timeout_seconds)
                } else {
                    state.cfg.server.first_event_timeout_seconds
                };
                let first_chunk_timeout = first_event_wait(
                    provider_timeout.saturating_sub(provider_started.elapsed()),
                    first_event_cap,
                );
                let first_event = first_event(&mut rx, first_chunk_timeout).await;
                // Post-response leak evidence is filled when the send loop
                // returns. A successful first chunk arrives before that, so
                // the span is recorded after the stream finishes.
                if !matches!(first_event, chat_service::FirstEvent::Chunk(_)) {
                    record_browser_setup(
                        &state.audit,
                        &request_id,
                        &provider_name,
                        Some(&diagnostics.attempt_id().to_string()),
                        browser_setup.take(),
                    )
                    .await;
                }
                let first_failure_reason = match &first_event {
                    chat_service::FirstEvent::Timeout => TIMEOUT_REASON,
                    chat_service::FirstEvent::Error(error) => safe_backend_reason(Some(error.kind)),
                    chat_service::FirstEvent::EmptyCompletion => "empty_completion",
                    chat_service::FirstEvent::Closed => "stream_closed_before_content",
                    chat_service::FirstEvent::Chunk(_) => "unclassified",
                };
                let first_failure_kind = match &first_event {
                    chat_service::FirstEvent::Timeout => {
                        Some(chat_backend::GatewayErrorKind::Timeout)
                    }
                    chat_service::FirstEvent::Error(error) => Some(error.kind),
                    chat_service::FirstEvent::EmptyCompletion
                    | chat_service::FirstEvent::Closed => {
                        Some(chat_backend::GatewayErrorKind::ProviderFailure)
                    }
                    chat_service::FirstEvent::Chunk(_) => None,
                };
                diagnostics.observe_first_event(&first_event);
                let first = match chat_service::classify_initial_stream_event(first_event) {
                    Ok(chunk) => chunk,
                    Err((message, gateway_error)) => {
                        diagnose_queue.consider(
                            &request_id,
                            &provider_name,
                            &provider_model,
                            "",
                            gateway_error.as_ref().map(|error| error.kind),
                            gateway_error
                                .as_ref()
                                .map(|error| error.message.as_str())
                                .or(Some(message.as_str())),
                        );
                        record_attempt_error(
                            &state.provider_sessions,
                            &state.metrics,
                            &mut diagnostics,
                            gateway_error.as_ref(),
                            queue_ms,
                            provider_started,
                            request_started,
                        );
                        rejections.note_after_admission(
                            &provider_name,
                            first_failure_reason,
                            may_fail_over_unconfirmed(&state, auto_model, &provider_name),
                        );
                        remember_refusal(&provider_name, first_failure_reason);
                        note_pool_attempt(
                            &mut attempted,
                            &provider_name,
                            "first_stream_event",
                            first_failure_reason,
                            true,
                        );
                        record_safe_attempt_failure(AttemptFailure {
                            provider_sessions: &state.provider_sessions,
                            audit: &state.audit,
                            provider_guard: &state.provider_guard,
                            router: &state.router,
                            diagnostic_epoch,
                            request_id: &request_id,
                            idempotency_key: idempotency_key.as_deref(),
                            provider: &provider_name,
                            stage: "first_stream_event",
                            reason: first_failure_reason,
                            kind: first_failure_kind,
                            provider_started,
                        });
                        last_err = Some(message);
                        if rejections.delivery_unknown {
                            break 'pool false;
                        }
                        continue;
                    }
                };
                if crate::provider_error_notice::is_failure_notice(
                    &provider_name,
                    Some(&first.content),
                ) {
                    let notice_error = chat_backend::GatewayError::provider_failure(
                        crate::provider_error_notice::notice_error_message(first.content.trim()),
                    );
                    diagnose_queue.consider(
                        &request_id,
                        &provider_name,
                        &provider_model,
                        &first.content,
                        Some(notice_error.kind),
                        Some(&notice_error.message),
                    );
                    record_attempt_error(
                        &state.provider_sessions,
                        &state.metrics,
                        &mut diagnostics,
                        Some(&notice_error),
                        queue_ms,
                        provider_started,
                        request_started,
                    );
                    rejections.note_after_admission(
                        &provider_name,
                        "provider_failure",
                        may_fail_over_unconfirmed(&state, auto_model, &provider_name),
                    );
                    remember_refusal(&provider_name, "provider_failure");
                    note_pool_attempt(
                        &mut attempted,
                        &provider_name,
                        "first_stream_event",
                        "provider_failure",
                        true,
                    );
                    record_safe_attempt_failure(AttemptFailure {
                        provider_sessions: &state.provider_sessions,
                        audit: &state.audit,
                        provider_guard: &state.provider_guard,
                        router: &state.router,
                        diagnostic_epoch,
                        request_id: &request_id,
                        idempotency_key: idempotency_key.as_deref(),
                        provider: &provider_name,
                        stage: "first_stream_event",
                        reason: "provider_failure",
                        kind: Some(notice_error.kind),
                        provider_started,
                    });
                    last_err = Some(notice_error.to_string());
                    continue;
                }
                let request_ttft_ms =
                    request_started.elapsed().as_millis().min(u64::MAX as u128) as u64;
                let provider_ttft_ms =
                    provider_started.elapsed().as_millis().min(u64::MAX as u128) as u64;
                state.metrics.record_request_first_content(
                    &provider_name,
                    request_kind,
                    true,
                    request_ttft_ms,
                );
                record_first_content_timing(
                    &state.audit,
                    &request_id,
                    &provider_name,
                    request_ttft_ms,
                    provider_ttft_ms,
                    "sse",
                );
                state
                    .router
                    .first_output()
                    .record(&provider_name, provider_ttft_ms);
                first_stream_chunk = Some(first);
            }

            let new_conv_id = conversation_id
                .clone()
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

            if req.stream {
                let mut dispatched = attempted.clone();
                note_pool_attempt(
                    &mut dispatched,
                    &provider_name,
                    "stream_dispatched",
                    "success",
                    true,
                );
                let dispatch_trail = pool_attempt_trail(&dispatched);
                state.refusal_memory.forget(&refusal_keys, &provider_name);
                state
                    .router
                    .record_observation_outcome(&provider_name, true, Instant::now());
                state.router.record_routing_outcome(
                    &provider_name,
                    true,
                    Some(provider_started.elapsed()),
                    Instant::now(),
                );
                state.provider_guard.record_success(&provider_name);
                credit_translation(
                    &state.router,
                    &state.audit,
                    &request_id,
                    &provider_name,
                    Some(true),
                );
                tracing::info!(
                    request_id = %request_id,
                    idempotency_key = ?idempotency_key,
                    provider = %provider_name,
                    attempts = dispatched.len(),
                    trail = ?dispatch_trail,
                    "chat request dispatched to stream"
                );
                return streamed_provider_response(StreamingAttempt {
                    state: state.clone(),
                    owner_key_id: owner_key_id.clone(),
                    windowed: windowed.clone(),
                    snapshot_marker: snapshot_marker.clone(),
                    snapshot_identity: snapshot_identity.clone(),
                    provider: provider_name.clone(),
                    model: req.model.clone(),
                    provider_model: provider_model.clone(),
                    conversation_id: new_conv_id,
                    request_id: request_id.clone(),
                    idempotency_key: idempotency_key.clone(),
                    attempt_trail: dispatch_trail,
                    attempt_count: dispatched.len(),
                    request_started,
                    provider_started,
                    completion_timeout: provider_timeout,
                    queue_ms,
                    prompt_tokens: estimate_tokens(&provider_prompt).max(client_prompt_tokens),
                    permit,
                    receiver: rx,
                    thread_observation,
                    browser_setup,
                    first_chunk: first_stream_chunk
                        .expect("streaming path prefetches its first chunk"),
                    diagnostics,
                    diagnostic_epoch,
                    idle_timeout: provider_idle_timeout,
                    response_model: serving_model(&state, &provider_name, &req.model),
                    follow_up: follow_up_plan,
                    tools: req.tool_set.clone(),
                    tool_nudge: tool_nudge_plan,
                    ignored_parameters: req.ignored_parameters(),
                    include_usage: req.include_usage(),
                });
            }

            // Keep the exclusive provider permit until the JSON attempt has fully
            // finished. Only an error before the first content can use failover.
            let response = json_provider_response(JsonAttempt {
                request_kind,
                state: &state,
                owner_key_id: &owner_key_id,
                windowed: &windowed,
                snapshot_marker: &snapshot_marker,
                snapshot_identity: &snapshot_identity,
                provider: &provider_name,
                model: &req.model,
                provider_model: &provider_model,
                conversation_id: &new_conv_id,
                request_id: &request_id,
                idempotency_key: idempotency_key.as_deref(),
                request_started,
                provider_started,
                completion_timeout: provider_timeout,
                queue_ms,
                prompt_tokens: estimate_tokens(&provider_prompt).max(client_prompt_tokens),
                receiver: rx,
                thread_observation,
                browser_setup,
                diagnostics,
                diagnostic_epoch,
                idle_timeout: provider_idle_timeout,
                response_model: serving_model(&state, &provider_name, &req.model),
                follow_up: follow_up_plan,
                tools: req.tool_set.clone(),
                tool_nudge: tool_nudge_plan,
                ignored_parameters: req.ignored_parameters(),
                diagnose_queue: &diagnose_queue,
            })
            .await;
            match response {
                Ok(response) => {
                    if response.status().is_success() {
                        state.refusal_memory.forget(&refusal_keys, &provider_name);
                        state.router.record_observation_outcome(
                            &provider_name,
                            true,
                            Instant::now(),
                        );
                        state.router.record_routing_outcome(
                            &provider_name,
                            true,
                            Some(provider_started.elapsed()),
                            Instant::now(),
                        );
                        state.provider_guard.record_success(&provider_name);
                        credit_translation(
                            &state.router,
                            &state.audit,
                            &request_id,
                            &provider_name,
                            Some(true),
                        );
                    }
                    let mut succeeded = attempted.clone();
                    note_pool_attempt(
                        &mut succeeded,
                        &provider_name,
                        "json_completion",
                        "success",
                        true,
                    );
                    log_lifecycle(
                        &req.model,
                        false,
                        "success",
                        succeeded.len(),
                        pool_attempt_trail(&succeeded).as_deref(),
                    );
                    return response;
                }
                Err((message, kind)) => {
                    rejections.note_after_admission(
                        &provider_name,
                        safe_backend_reason(kind),
                        may_fail_over_unconfirmed(&state, auto_model, &provider_name),
                    );
                    remember_refusal(&provider_name, safe_backend_reason(kind));
                    note_pool_attempt(
                        &mut attempted,
                        &provider_name,
                        "json_completion",
                        safe_backend_reason(kind),
                        true,
                    );
                    last_err = Some(message);
                    if rejections.delivery_unknown {
                        break 'pool false;
                    }
                    continue;
                }
            }
        }

        if !deferred_demoted.is_empty() && !refusal_routing_wait_emitted {
            refusal_routing_wait_emitted = true;
            state.audit.span(
                &request_id,
                "refusal_routing_wait",
                None,
                None,
                serde_json::json!({ "deferred": deferred_demoted, "waiting_for": busy_non_demoted }),
            );
        }
        if pool_fully_capped(&candidates, &capped, |name| rejections.contains(name)) {
            pool_all_capped = true;
            break 'pool false;
        }
        // Every candidate rejected this request: waiting cannot change that.
        if rejections.covers_all(&candidates) {
            break 'pool false;
        }
        // A full pool pass admitted nothing. Wait for the earliest
        // recoverable provider while inside the availability budget;
        // otherwise fall through to the historical error mapping below.
        let all_busy = candidate_count > 0 && busy_count == candidate_count;
        let pool_head = candidates.first().map(String::as_str).unwrap_or("pool");
        // Only providers that can still take THIS request decide the wait: a
        // provider that already refused it looks available but is skipped,
        // which made the pool spin 1 s at a time until the budget ran out
        // instead of waiting for the real cooldown (#1938).
        let pool_deadline = if rejections.refused.is_empty() {
            availability_deadline
        } else {
            refusal_deadline
        };
        let admissible: Vec<String> = candidates
            .iter()
            .filter(|name| !rejections.contains(name))
            .cloned()
            .collect();
        match chat_service::availability_decision(&state, &admissible) {
            chat_service::AvailabilityDecision::Admit => {
                // Apparent availability but the pass admitted nothing
                // (permit race, pacing, worker flap). Back off briefly so a
                // tight loop cannot hot-spin inside the budget. When every
                // candidate is only busy, the slot frees when its request
                // ends: queue for it on the longer busy budget.
                const ADMIT_BACKOFF: std::time::Duration = std::time::Duration::from_secs(1);
                let deadline = if busy_count > 0 {
                    pool_deadline.max(busy_deadline)
                } else {
                    pool_deadline
                };
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining < ADMIT_BACKOFF {
                    break 'pool all_busy;
                }
                let step = ADMIT_BACKOFF.min(remaining);
                state.audit.span(
                    &request_id,
                    "availability_wait",
                    None,
                    None,
                    serde_json::json!({ "wait_ms": step.as_millis().min(u64::MAX as u128) as u64, "reason": if all_busy { "provider_busy" } else { "admitted_nothing" } }),
                );
                state.metrics.record_chat_phase(
                    pool_head,
                    "availability_wait",
                    step.as_millis().min(u64::MAX as u128) as u64,
                );
                tokio::time::sleep(step).await;
            }
            chat_service::AvailabilityDecision::Wait(wait) => {
                let remaining = pool_deadline.saturating_duration_since(Instant::now());
                let step = wait.min(remaining);
                if step.is_zero() {
                    break 'pool all_busy;
                }
                state.audit.span(
                    &request_id,
                    "availability_wait",
                    None,
                    None,
                    serde_json::json!({ "wait_ms": step.as_millis().min(u64::MAX as u128) as u64, "reason": "providers_cooling_down" }),
                );
                tracing::info!(
                    request_id = %request_id,
                    idempotency_key = ?idempotency_key,
                    wait_ms = step.as_millis().min(u64::MAX as u128) as u64,
                    attempted_providers = ?attempted,
                    "all pool providers cooling down; waiting for recovery before retry"
                );
                state.metrics.record_chat_phase(
                    pool_head,
                    "availability_wait",
                    step.as_millis().min(u64::MAX as u128) as u64,
                );
                tokio::time::sleep(step).await;
            }
            chat_service::AvailabilityDecision::Exhausted => break 'pool all_busy,
        }
    };
    if rejections.ends_unconfirmed() {
        // An agent tool turn that ends unconfirmed costs the client its whole
        // run (OpenCode stops on the 424). Count it like a tool turn that
        // ended as text, so a provider that keeps stalling is tried after the
        // others for tool requests (#2217). Nothing is re-sent.
        if agent_turn && req.tool_set.is_some() {
            if let Some(stalled) = attempted.iter().rev().find(|outcome| outcome.admitted) {
                state
                    .tool_turn_memory
                    .record(&stalled.provider, false, Instant::now());
            }
        }
        // The prompt may already be with the provider (live: one OpenCode
        // prompt reached ChatGPT twice via failover + client retry and its
        // GitHub connector opened two PRs). End with a non-retryable 424.
        tracing::warn!(
            request_id = %request_id,
            idempotency_key = ?idempotency_key,
            attempted_providers = ?attempted,
            "provider delivery unknown; not failing over or inviting a retry"
        );
        log_lifecycle(
            &req.model,
            req.stream,
            "delivery_unknown",
            attempted.len(),
            pool_attempt_trail(&attempted).as_deref(),
        );
        return chat_backend::GatewayError::typed(
            chat_backend::GatewayErrorKind::DeliveryUnknown,
            "provider did not confirm or finish the submitted prompt; it may have been delivered",
            false,
        )
        .into_response();
    }
    if pool_all_capped {
        log_lifecycle(
            &req.model,
            req.stream,
            "daily_cap",
            attempted.len(),
            pool_attempt_trail(&attempted).as_deref(),
        );
        let mut response = api_error(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limit_error",
            "daily_cap_reached",
            "all providers reached their daily request cap",
        );
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        response.headers_mut().insert(
            axum::http::header::RETRY_AFTER,
            axum::http::HeaderValue::from(seconds_until_next_utc_midnight(now)),
        );
        return response;
    }
    if pool_all_busy {
        // The typed backend boundary preserves the historical OpenAI error
        // code, message, and Retry-After without duplicating HTTP rendering.
        log_lifecycle(
            &req.model,
            req.stream,
            "busy",
            attempted.len(),
            pool_attempt_trail(&attempted).as_deref(),
        );
        return chat_backend::GatewayError::provider_busy("provider slots exhausted")
            .into_response();
    }

    // The final attempt error may originate from a provider HTML page, a
    // browser driver, or a transient transport failure. Never echo it back
    // to the API client, since it can contain account/session metadata or
    // credentials. The request ID and per-provider outcome metrics provide
    // safe correlation without exposing raw upstream diagnostics.
    //
    // Tell OpenAI-compatible clients when to come back: the pool already
    // tracks each degraded provider's cooldown, so publish the earliest
    // one. A retry then has the best chance of admission instead of
    // hot-looping against a cooling pool.
    let retry_after_secs = match chat_service::availability_decision(&state, &candidates) {
        chat_service::AvailabilityDecision::Wait(wait) => {
            Some(wait.as_secs().saturating_add(1).max(1))
        }
        chat_service::AvailabilityDecision::Admit
        | chat_service::AvailabilityDecision::Exhausted => None,
    };

    // Same reference shape as a delivered answer, naming the last provider
    // tried, so a failed turn can be traced in the request audit too.
    let failure_reference = state.cfg.server.response_reference.then(|| {
        crate::response_ref::reference(
            attempted
                .last()
                .map(|outcome| outcome.provider.as_str())
                .unwrap_or("gateway"),
            None,
            conversation_id.as_deref().unwrap_or_default(),
            &request_id,
        )
    });
    if rejections.refusal_is_final(&candidates, &attempted) {
        // An eligible provider declined this exact request and no other
        // candidate made an attempt a retry could repeat. Like an
        // OpenAI content-policy refusal it is a 4xx: retrying the same
        // request cannot succeed, and clients do not retry 4xx (OpenCode
        // retried the previous 502 eleven times in seven minutes).
        tracing::warn!(
            request_id = %request_id,
            idempotency_key = ?idempotency_key,
            attempted_providers = ?attempted,
            "every eligible provider declined the request"
        );
        log_lifecycle(
            &req.model,
            req.stream,
            "refused",
            attempted.len(),
            pool_attempt_trail(&attempted).as_deref(),
        );
        return all_providers_refused_response(
            pool_attempt_trail(&attempted).as_deref(),
            failure_reference.as_deref(),
            req.tool_set.is_some(),
        );
    }

    // The final attempt error may originate from a provider HTML page, a
    // browser driver, or a transient transport failure. Never echo it back
    // to the API client, since it can contain account/session metadata or
    // credentials. The request ID and per-provider outcome metrics provide
    // safe correlation without exposing raw upstream diagnostics.
    tracing::warn!(
        request_id = %request_id,
        idempotency_key = ?idempotency_key,
        had_provider_error = last_err.is_some(),
        attempted_providers = ?attempted,
        "all eligible provider attempts exhausted"
    );
    log_lifecycle(
        &req.model,
        req.stream,
        "error",
        attempted.len(),
        pool_attempt_trail(&attempted).as_deref(),
    );
    if let Some(error) = account_error(&state, &candidates, &attempted) {
        return error.into_response();
    }
    unavailable_provider_response(
        last_err.as_deref(),
        retry_after_secs,
        pool_attempt_trail(&attempted).as_deref(),
        failure_reference.as_deref(),
    )
}

#[cfg(test)]
mod conversation_header_tests {
    use super::*;

    #[tokio::test]
    async fn duplicate_conversation_ids_fail_closed_before_provider_dispatch() {
        for (first, second) in [
            ("router_dup_001", "router_dup_002"),
            ("router_dup_001", "router_dup_001"),
        ] {
            let mut headers = HeaderMap::new();
            headers.append(
                "X-Conversation-Id",
                axum::http::HeaderValue::from_str(first).unwrap(),
            );
            headers.append(
                "X-Conversation-Id",
                axum::http::HeaderValue::from_str(second).unwrap(),
            );
            let body = axum::body::Bytes::from_static(
                br#"{"model":"auto","messages":[{"role":"user","content":"synthetic prompt"}]}"#,
            );
            let Err(response) = prepare_chat_request(&headers, None, Ok(body)) else {
                panic!("ambiguous conversation IDs must be rejected before routing");
            };
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let bytes = axum::body::to_bytes((*response).into_body(), 65_536)
                .await
                .unwrap();
            let error: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(error["error"]["code"], "invalid_conversation_id");
        }
    }
}

/// Whether an unconfirmed send to `provider` may fail over (model "auto"
/// and the provider's `failover_after_unconfirmed`).
fn may_fail_over_unconfirmed(state: &AppState, auto_model: bool, provider: &str) -> bool {
    auto_model
        && state
            .cfg
            .provider(provider)
            .is_some_and(|config| config.failover_after_unconfirmed)
}

/// The streaming first-event wait: the provider's remaining budget, capped by
/// `server.first_event_timeout_seconds` so a stuck provider times out (and
/// the pool fails over) before a client with a 300 s timeout leaves (#2080).
fn first_event_wait(remaining: std::time::Duration, cap_seconds: u64) -> std::time::Duration {
    remaining.min(std::time::Duration::from_secs(cap_seconds))
}

#[cfg(test)]
mod first_stream_admission_tests {
    #[test]
    fn first_event_wait_is_capped_by_the_server_setting() {
        use std::time::Duration;
        assert_eq!(
            super::first_event_wait(Duration::from_secs(300), 240),
            Duration::from_secs(240)
        );
        assert_eq!(
            super::first_event_wait(Duration::from_secs(30), 240),
            Duration::from_secs(30)
        );
    }

    use super::*;

    #[test]
    fn first_stream_classifier_preserves_success_and_typed_errors() {
        let chunk = chat_backend::ChatEvent {
            content: "hello".to_owned(),
            done: false,
            provider_tool_calls: 0,
        };
        assert_eq!(
            chat_service::classify_initial_stream_event(FirstEvent::Chunk(chunk.clone())).unwrap(),
            chunk,
        );
        let timeout = chat_backend::GatewayError::timeout("provider timed out");
        let (message, typed) =
            chat_service::classify_initial_stream_event(FirstEvent::Error(timeout.clone()))
                .unwrap_err();
        assert_eq!(message, "provider timed out");
        assert_eq!(typed, Some(timeout));
    }

    #[test]
    fn first_stream_classifier_keeps_stable_failure_reasons() {
        for (event, expected) in [
            (
                FirstEvent::EmptyCompletion,
                "provider completed without output before stream started",
            ),
            (
                FirstEvent::Closed,
                "provider stream closed before first output",
            ),
            (
                FirstEvent::Timeout,
                "provider timed out before first output",
            ),
        ] {
            let (message, typed) = chat_service::classify_initial_stream_event(event).unwrap_err();
            assert_eq!(message, expected);
            assert!(typed.is_none());
        }
    }
}

#[cfg(test)]
mod provider_send_planner_tests {
    use super::*;

    fn m(role: &str, content: &str) -> ChatMessage {
        ChatMessage {
            role: role.to_owned(),
            content: content.to_owned(),
        }
    }

    fn saved_thread(provider: &str, model: &str, url: &str, marker: &str) -> ProviderThread {
        ProviderThread {
            conversation_id: "conversation-123".to_owned(),
            provider: provider.to_owned(),
            thread_url: url.to_owned(),
            synced_through_message_id: Some(marker.to_owned()),
            model: Some(model.to_owned()),
            updated_at: 0,
        }
    }

    #[test]
    fn synchronized_chatgpt_followup_uses_only_new_message_on_saved_thread() {
        let history = vec![m("user", "old question"), m("assistant", "old answer")];
        let incoming = vec![
            m("user", "old question"),
            m("assistant", "old answer"),
            m("user", "new question"),
        ];
        let marker = transcript_marker(&history);
        let (prompt, thread_url) = chat_service::plan_provider_send(
            "chatgpt",
            "chatgpt/test",
            &history,
            &incoming,
            Some(saved_thread(
                "chatgpt",
                "chatgpt/test",
                "https://chatgpt.com/c/thread_123",
                &marker,
            )),
            1000,
            "bounded canonical transcript",
        );
        assert_eq!(
            thread_url.as_deref(),
            Some("https://chatgpt.com/c/thread_123")
        );
        assert!(prompt.contains("new question"));
        assert!(!prompt.contains("old answer"));
    }

    #[test]
    fn stale_marker_changed_model_or_invalid_thread_replays_without_reopen() {
        let history = vec![m("user", "old question"), m("assistant", "old answer")];
        let incoming = vec![
            m("user", "old question"),
            m("assistant", "old answer"),
            m("user", "new question"),
        ];
        let marker = transcript_marker(&history);
        let inputs = [
            saved_thread(
                "chatgpt",
                "chatgpt/test",
                "https://chatgpt.com/c/thread_123",
                "stale",
            ),
            saved_thread(
                "chatgpt",
                "chatgpt/other",
                "https://chatgpt.com/c/thread_123",
                &marker,
            ),
            saved_thread(
                "chatgpt",
                "chatgpt/test",
                "https://evil.example/c/thread_123",
                &marker,
            ),
            saved_thread(
                "claude",
                "chatgpt/test",
                "https://chatgpt.com/c/thread_123",
                &marker,
            ),
        ];
        for thread in inputs {
            let (prompt, thread_url) = chat_service::plan_provider_send(
                "chatgpt",
                "chatgpt/test",
                &history,
                &incoming,
                Some(thread),
                1000,
                "bounded canonical transcript",
            );
            assert!(
                thread_url.is_none(),
                "replay must never reuse a stale remote thread"
            );
            assert!(prompt.contains("CONVERSATION_CONTEXT_BEGIN"));
            assert!(prompt.contains("bounded canonical transcript"));
        }
    }
}

#[cfg(test)]
mod completion_response_builder_tests {
    use super::*;

    #[test]
    fn sse_role_content_and_terminal_chunks_share_identity_and_openai_shape() {
        let identity = CompletionIdentity::new();
        let model = "fixture-model";
        let role = sse_completion_chunk(
            &identity,
            model,
            serde_json::json!({ "role": "assistant" }),
            None,
        );
        let content = sse_completion_chunk(
            &identity,
            model,
            serde_json::json!({ "content": "fixture output" }),
            None,
        );
        let finish = sse_completion_chunk(&identity, model, serde_json::json!({}), Some("stop"));

        for chunk in [&role, &content, &finish] {
            assert_eq!(chunk["id"], role["id"]);
            assert_eq!(chunk["created"], role["created"]);
            let id = chunk["id"]
                .as_str()
                .unwrap()
                .strip_prefix("chatcmpl-")
                .unwrap();
            assert!(uuid::Uuid::parse_str(id).is_ok());
            assert_eq!(chunk["model"], model);
            assert_eq!(chunk["object"], "chat.completion.chunk");
            assert_eq!(chunk["choices"][0]["index"], 0);
            assert!(chunk["created"].as_i64().is_some());
        }
        assert_eq!(role["choices"][0]["delta"]["role"], "assistant");
        assert_eq!(content["choices"][0]["delta"]["content"], "fixture output");
        assert_eq!(role["choices"][0]["finish_reason"], serde_json::Value::Null);
        assert_eq!(
            content["choices"][0]["finish_reason"],
            serde_json::Value::Null
        );
        assert_eq!(finish["choices"][0]["delta"], serde_json::json!({}));
        assert_eq!(finish["choices"][0]["finish_reason"], "stop");
    }

    #[test]
    fn json_response_preserves_usage_and_conversation_identity() {
        let conversation_id = "fixture-conversation-123";
        let content = "Hello from a fixture";
        let body = json_completion_body(
            &CompletionIdentity::new(),
            conversation_id,
            "fixture-request-123",
            "fixture-model",
            content,
            11,
        );
        let id = body["id"]
            .as_str()
            .unwrap()
            .strip_prefix("chatcmpl-")
            .unwrap();
        assert!(uuid::Uuid::parse_str(id).is_ok());
        assert_eq!(body["conversation_id"], conversation_id);
        assert_eq!(body["model"], "fixture-model");
        assert_eq!(body["choices"][0]["message"]["content"], content);
        assert_eq!(body["choices"][0]["finish_reason"], "stop");
        assert_eq!(body["usage"]["prompt_tokens"], 11);
        assert_eq!(body["usage"]["completion_tokens"], estimate_tokens(content));
        assert_eq!(body["usage"]["total_tokens"], 11 + estimate_tokens(content));
        assert_eq!(body["x_usage_estimated"], true);
    }

    #[test]
    fn both_transports_keep_identity_and_only_sse_has_streaming_headers() {
        let json = completion_response_headers(
            "fixture-conversation-123",
            "chatgpt",
            "fixture-model",
            false,
        );
        let sse = completion_response_headers(
            "fixture-conversation-123",
            "chatgpt",
            "fixture-model",
            true,
        );
        assert_eq!(json.get("X-Conversation-Id"), sse.get("X-Conversation-Id"));
        assert!(json.get("X-Accel-Buffering").is_none());
        assert!(json.get("Cache-Control").is_none());
        assert_eq!(sse.get("Content-Type").unwrap(), "text/event-stream");
        assert_eq!(sse.get("Cache-Control").unwrap(), "no-cache");
        assert_eq!(sse.get("X-Accel-Buffering").unwrap(), "no");
    }
}
