//! Non-streaming JSON completion lifecycle, retry boundary, and durable commit.
use super::*;

pub(super) async fn json_provider_response(
    attempt: JsonAttempt<'_>,
) -> std::result::Result<Response, (String, Option<crate::chat_backend::GatewayErrorKind>)> {
    let JsonAttempt {
        request_kind,
        state,
        owner_key_id,
        windowed,
        snapshot_marker,
        snapshot_identity,
        provider,
        model,
        provider_model,
        conversation_id,
        request_id,
        idempotency_key,
        request_started,
        provider_started,
        completion_timeout,
        queue_ms,
        prompt_tokens,
        receiver,
        thread_observation,
        browser_setup,
        mut diagnostics,
        diagnostic_epoch,
        idle_timeout,
        response_model,
        follow_up,
        tools,
        tool_nudge,
        ignored_parameters,
        diagnose_queue,
    } = attempt;
    let collected = state
        .chat_service
        .collect_with_timeout_observed(
            receiver,
            provider_started,
            completion_timeout,
            idle_timeout,
            &mut diagnostics,
        )
        .await;
    super::record_browser_setup(
        &state.audit,
        request_id,
        provider,
        Some(&diagnostics.attempt_id().to_string()),
        browser_setup,
    )
    .await;
    let mut full = collected.content;
    let mut failed = collected.error;
    // A provider failure notice is not an answer: fail over, and ask the
    // same provider in a separate session to explain the notice.
    let notice = crate::provider_error_notice::notice_from_attempt(
        provider,
        &full,
        failed.as_ref().map(|error| error.message.as_str()),
    );
    // First-content timing belongs to a real answer, not a failure notice
    // that will fail over.
    if notice.is_none() {
        if let Some(first_content) = collected.first_event_elapsed {
            let request_ttft = provider_started
                .saturating_duration_since(request_started)
                .saturating_add(first_content);
            let request_ttft_ms = request_ttft.as_millis().min(u64::MAX as u128) as u64;
            let provider_ttft_ms = first_content.as_millis().min(u64::MAX as u128) as u64;
            state.metrics.record_request_first_content(
                provider,
                request_kind,
                false,
                request_ttft_ms,
            );
            super::record_first_content_timing(
                &state.audit,
                request_id,
                provider,
                request_ttft_ms,
                provider_ttft_ms,
                "json",
            );
        }
    }
    if let Some(notice) = notice {
        diagnose_queue.consider(
            request_id,
            provider,
            provider_model,
            &full,
            failed.as_ref().map(|error| error.kind),
            failed
                .as_ref()
                .map(|error| error.message.as_str())
                .or(Some(notice.as_str())),
        );
        if failed.is_none() {
            failed = Some(crate::chat_backend::GatewayError::provider_failure(
                crate::provider_error_notice::notice_error_message(&notice),
            ));
        }
        full.clear();
    }
    // An answer that stopped partway gets the configured follow-up (#1951);
    // the continuation is appended and the whole answer committed.
    let mut follow_ups_sent = 0u32;
    let mut followed_up = false;
    while let (Some(error), Some(plan)) = (failed.as_ref(), follow_up.as_ref()) {
        if !plan.applies(error, &full, follow_ups_sent) {
            break;
        }
        follow_ups_sent += 1;
        follow_up::record(state, request_id, provider, follow_ups_sent, error, &full);
        let stream = follow_up::send(state, provider, plan, &full, diagnostics.correlation()).await;
        let events = match stream {
            Ok(events) => events,
            Err(error) => {
                failed = Some(error);
                break;
            }
        };
        let continued = state
            .chat_service
            .collect_with_idle_timeout(events, Instant::now(), plan.timeout, idle_timeout)
            .await;
        failed = continued.error;
        if !continued.content.is_empty() {
            full.push_str(follow_up::separator(&full));
            full.push_str(&continued.content);
        }
        followed_up = true;
    }
    let mut provider_tool_calls = collected.provider_tool_calls;
    let mut nudge_kept: Option<bool> = None;
    // A tool request whose answer cannot continue the client's work gets one
    // corrective follow-up (#1984).
    if let (None, Some(plan)) = (failed.as_ref(), tool_nudge.as_ref()) {
        if let Some(plan) = plan.nudge_for(tools.as_ref(), &full, collected.provider_tool_calls) {
            follow_up::record_tool_nudge(
                state,
                request_id,
                provider,
                collected.provider_tool_calls,
            );
            match follow_up::send(state, provider, &plan, &full, diagnostics.correlation()).await {
                Ok(events) => {
                    let continued = state
                        .chat_service
                        .collect_with_idle_timeout(
                            events,
                            Instant::now(),
                            plan.timeout,
                            idle_timeout,
                        )
                        .await;
                    // A failed nudge keeps the original, complete answer.
                    provider_tool_calls += continued.provider_tool_calls;
                    let merged =
                        follow_up::merge_nudge(&plan, tools.as_ref(), &full, &continued.content);
                    if continued.error.is_none() {
                        nudge_kept = Some(crate::tool_turn_memory::nudge_kept_loop(
                            merged.is_some(),
                            &continued.content,
                        ));
                    }
                    if let (None, Some(merged)) = (continued.error, merged) {
                        full = merged;
                        followed_up = true;
                    }
                }
                Err(error) => {
                    tracing::warn!(request_id = %request_id, provider = %provider, error_kind = ?error.kind, "tool nudge could not be sent");
                }
            }
        }
    }
    if failed.is_none() {
        super::record_tool_turn(
            state,
            provider,
            tools.as_ref(),
            tool_nudge.is_some(),
            nudge_kept,
            &full,
        );
    }
    let ttft_ms = collected
        .first_event_elapsed
        .map(|elapsed| elapsed.as_millis().min(u64::MAX as u128) as u64);
    let provider_work_ms = provider_started.elapsed().as_millis().min(u64::MAX as u128) as u64;
    let total_ms = request_started.elapsed().as_millis().min(u64::MAX as u128) as u64;
    if let Some(error) = failed {
        diagnostics.health_scope().publish_post_admission(
            &state.provider_sessions,
            provider,
            Err(&error),
        );
        diagnostics.audit_partial_output(&full);
        record_safe_attempt_failure(AttemptFailure {
            provider_sessions: &state.provider_sessions,
            audit: &state.audit,
            provider_guard: &state.provider_guard,
            router: &state.router,
            diagnostic_epoch,
            request_id,
            idempotency_key,
            provider,
            stage: "json_completion",
            reason: safe_backend_reason(Some(error.kind)),
            kind: Some(error.kind),
            provider_started,
        });
        let message = error.to_string();
        chat_service::record_provider_outcome(
            &state.metrics,
            chat_service::ProviderOutcome {
                request_id,
                idempotency_key,
                provider,
                outcome: "error",
                queue_ms,
                ttft_ms,
                provider_work_ms,
                total_ms,
            },
        );
        if full.is_empty() {
            tracing::warn!(request_id = %request_id, idempotency_key = ?idempotency_key, provider = %provider, error_kind = ?error.kind, retryable = error.retryable, "provider failed before output; considering fallback");
            return Err((message, Some(error.kind)));
        }
        tracing::warn!(request_id = %request_id, idempotency_key = ?idempotency_key, provider = %provider, error_kind = ?error.kind, retryable = error.retryable, "provider failed after partial output");
        return Ok(api_error(
            StatusCode::BAD_GATEWAY,
            "provider_error",
            "partial_response",
            format!(
                "provider failed after emitting a partial response on {provider} [{}]; the turn was not committed",
                safe_backend_reason(Some(error.kind))
            ),
        ));
    }

    diagnostics.audit_response(&full, followed_up);
    // A tool request's answer is stored in its canonical transcript form so
    // the client's replayed history matches the stored conversation.
    let outcome = resolve_turn(
        tools.as_ref(),
        full,
        provider_tool_calls,
        &diagnostics,
        state.router.tool_usage(),
    );
    let full = outcome.stored_turn();

    // A follow-up answered in a new provider chat: neither thread holds
    // this exact turn, so none is recorded for reuse.
    let thread_observation = if followed_up {
        None
    } else {
        thread_observation.and_then(|mut rx| rx.try_recv().ok())
    };
    let reference = state.cfg.server.response_reference.then(|| {
        crate::response_ref::reference(
            provider,
            thread_observation
                .as_ref()
                .and_then(|observation| observation.url_for(provider)),
            conversation_id,
            request_id,
        )
    });
    let persist_error = chat_service::finalize_provider_attempt(
        state,
        owner_key_id,
        conversation_id,
        windowed,
        &full,
        model,
        chat_service::AttemptTelemetry {
            health_scope: diagnostics.health_scope(),
            snapshot_marker,
            snapshot_identity,
            request_id,
            idempotency_key,
            provider,
            queue_ms,
            ttft_ms,
            provider_work_ms,
            request_started,
            stream_failed: false,
            thread_observation,
        },
    )
    .await;
    if let Some(error) = persist_error {
        tracing::error!(
            request_id,
            idempotency_key = ?idempotency_key,
            provider,
            failure_category = persistence_failure_log_category(&error),
            "conversation persistence failed"
        );
        return Ok(api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "memory_persistence_failed",
            "conversation could not be persisted",
        ));
    }

    // Stored memory keeps the plain answer; only the delivered copy carries
    // the reference. Tool calls carry it only in `x_response_ref`: their
    // text goes back to the model as history.
    let delivered = match &reference {
        Some(reference) if outcome.calls().is_empty() => {
            format!("{full}{}", crate::response_ref::footer(reference))
        }
        _ => full,
    };
    let mut body = json_completion_body(
        &CompletionIdentity::new(),
        conversation_id,
        request_id,
        &response_model,
        &delivered,
        prompt_tokens,
    );
    if !outcome.calls().is_empty() {
        body = crate::chat_render::into_tool_calls_body(body, outcome.text(), outcome.calls());
    }
    if let Some(wire) = outcome.wire(tools.is_some(), provider_tool_calls) {
        body["x_gateway_outcome"] = wire;
    }
    if !ignored_parameters.is_empty() {
        body["x_gateway_ignored_parameters"] = serde_json::json!(ignored_parameters);
    }
    if let Some(reference) = reference {
        body["x_response_ref"] = serde_json::json!(reference);
    }
    let headers = completion_response_headers(conversation_id, provider, &response_model, false);
    Ok((headers, Json(body)).into_response())
}
