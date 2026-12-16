//! SSE completion lifecycle with permit retention and transactional finalization.
use super::*;

pub(super) fn streamed_provider_response(attempt: StreamingAttempt) -> Response {
    let StreamingAttempt {
        state: state_c,
        owner_key_id: owner_key_id_c,
        windowed: windowed_c,
        snapshot_marker: snapshot_marker_c,
        snapshot_identity: snapshot_identity_c,
        provider: provider_c,
        model: model_c,
        provider_model: _provider_model_c,
        conversation_id: conv_stream,
        request_id: request_id_c,
        idempotency_key: idempotency_key_c,
        attempt_trail: attempt_trail_c,
        attempt_count: attempt_count_c,
        request_started: request_started_c,
        provider_started: provider_started_c,
        completion_timeout: completion_timeout_c,
        queue_ms: queue_ms_c,
        prompt_tokens: prompt_tokens_c,
        permit,
        receiver: mut rx,
        thread_observation,
        first_chunk,
        diagnostics,
        diagnostic_epoch,
        idle_timeout: idle_timeout_c,
        response_model: response_model_c,
    } = attempt;
    let conversation_for_headers = conv_stream.clone();
    let provider_for_headers = provider_c.clone();
    let identity = CompletionIdentity::new();
    // Headers are fixed before the stream starts so the owned model string
    // is not borrowed back after the streaming generator moves it.
    let headers = completion_response_headers(
        &conversation_for_headers,
        &provider_for_headers,
        &response_model_c,
        true,
    );
    // The first chunk was observed at admission, even if the body is never polled.
    let sse_stream = async_stream::stream! {
        let mut diagnostics = diagnostics;
        let _permit = permit;
        let mut accumulator = chat_service::ResponseAccumulator::new(provider_started_c);
        let completion_deadline =
            chat_service::completion_deadline(provider_started_c, completion_timeout_c);
        // Stall cutoff: absolute cap, tightening to last-content + idle once
        // the response starts flowing, so a silent provider stops holding its
        // exclusive slot long before the full provider timeout burns.
        let mut progress = chat_service::ProgressDeadline::new(completion_deadline, idle_timeout_c);
        // OpenAI-compatible clients expect the assistant role on the
        // first stream chunk, before content deltas.
        let role = sse_completion_chunk(
            &identity,
            &response_model_c,
            serde_json::json!({ "role": "assistant" }),
            None,
        );
        yield Ok::<_, anyhow::Error>(Event::default().data(role.to_string()));
        // The same terminal-aware reducer drives both SSE and JSON
        // responses, including TTFT, partial errors, and channel closure.
        let mut pending: Option<Result<chat_backend::ChatEvent, chat_backend::GatewayError>> = Some(Ok(first_chunk));
        while let Some(item) = match pending.take() {
            Some(item) => Some(item),
            None => chat_service::recv_with_deadline(
                &mut rx,
                progress.deadline(),
                Some(&mut diagnostics),
            ).await,
        } {
            let update = accumulator.push(item);
            let done_after_delta =
                matches!(&update, chat_service::StreamUpdate::CompleteWithDelta(_));
            match update {
                chat_service::StreamUpdate::Delta(content)
                | chat_service::StreamUpdate::CompleteWithDelta(content) => {
                    if content.is_empty() {
                        // Provider keepalive: page text changed with
                        // nothing safe to emit yet. Activity for the
                        // stall cutoff, never client-visible noise.
                        progress.note_progress();
                        continue;
                    }
                    progress.note_progress();
                    let data = sse_completion_chunk(
                        &identity,
                        &response_model_c,
                        serde_json::json!({ "content": content }),
                        None,
                    );
                    yield Ok::<_, anyhow::Error>(Event::default().data(data.to_string()));
                    if done_after_delta {
                        break;
                    }
                }
                chat_service::StreamUpdate::Complete => break,
                chat_service::StreamUpdate::Failed => {
                    tracing::warn!(request_id = %request_id_c, idempotency_key = ?idempotency_key_c, provider = %provider_c, "provider stream failed; partial response not committed");
                    break;
                }
            }
        }
        let collected = accumulator.finish();
        diagnostics.reducer_finished();
        let full = collected.content;
        let ttft_ms = collected
            .first_event_elapsed
            .map(|elapsed| elapsed.as_millis().min(u64::MAX as u128) as u64);
        let provider_gateway_error = collected.error;
        // A failed reducer will never consume another provider event. Close
        // its receiver before finalization or yielding an error to a slow
        // client. Retain the provider permit until the existing body boundary.
        if provider_gateway_error.is_some() {
            drop(rx);
        }
        // Publish the observed reducer failure before awaiting finalization.
        // Dropped bodies without a reducer failure are not provider errors.
        if let Some(error) = provider_gateway_error.as_ref() {
            diagnostics.audit_partial_output(&full);
            record_safe_attempt_failure(AttemptFailure {
                provider_sessions: &state_c.provider_sessions,
                audit: &state_c.audit,
                diagnostic_epoch,
                request_id: &request_id_c,
                idempotency_key: idempotency_key_c.as_deref(),
                provider: &provider_c,
                stage: "sse_completion",
                reason: safe_backend_reason(Some(error.kind)),
                provider_started: provider_started_c,
            });
        }
        let stream_error = provider_gateway_error.as_ref().map(|error| {
            // Name the failed provider and its stable error category: the
            // terminal chunk is what a retrying client actually reads.
            // Provider names and fixed categories are safe to expose.
            let reason = safe_backend_reason(Some(error.kind));
            if error.message == chat_service::INCOMPLETE_PROVIDER_STREAM {
                format!("provider stream closed before terminal completion on {provider_c} [{reason}]; partial response was not committed")
            } else {
                format!("provider stream failed on {provider_c} [{reason}]; partial response was not committed")
            }
        });

        let provider_work_ms = provider_started_c.elapsed().as_millis().min(u64::MAX as u128) as u64;
        let thread_observation = thread_observation.and_then(|mut rx| rx.try_recv().ok());
        let reference = state_c.cfg.server.response_reference.then(|| {
            crate::response_ref::reference(
                &provider_c,
                thread_observation
                    .as_ref()
                    .and_then(|observation| observation.url_for(&provider_c)),
                &conv_stream,
                &request_id_c,
            )
        });
        let persist_error = chat_service::finalize_provider_attempt(
            &state_c,
            &owner_key_id_c,
            &conv_stream,
            &windowed_c,
            &full,
            &model_c,
            chat_service::AttemptTelemetry {
                health_scope: diagnostics.health_scope(),
                snapshot_marker: &snapshot_marker_c,
                snapshot_identity: &snapshot_identity_c,
                request_id: &request_id_c,
                idempotency_key: idempotency_key_c.as_deref(),
                provider: &provider_c,
                queue_ms: queue_ms_c,
                ttft_ms,
                provider_work_ms,
                request_started: request_started_c,
                stream_failed: stream_error.is_some(),
                thread_observation,
            },
        )
        .await;
        let lifecycle_outcome = if stream_error.is_some() || persist_error.is_some() {
            "error"
        } else {
            "success"
        };
        log_chat_lifecycle(ChatLifecycle {
            metrics: &state_c.metrics,
            audit: &state_c.audit,
            request_id: &request_id_c,
            idempotency_key: idempotency_key_c.as_deref(),
            model: &model_c,
            stream: true,
            outcome: lifecycle_outcome,
            attempts: attempt_count_c,
            trail: attempt_trail_c.as_deref(),
            total_ms: request_started_c.elapsed().as_millis().min(u64::MAX as u128) as u64,
        });
        if let Some(message) = stream_error {
            // Only typed provider authentication failures require
            // re-login. Never infer that from arbitrary upstream text.
            // A terminal stream error means an admitted attempt failed, so
            // it escalates the degraded cooldown like other post-admission
            // failures instead of merely re-arming the base one.
            if let Some(error) = provider_gateway_error.as_ref() {
                diagnostics.health_scope().publish_post_admission(
                    &state_c.provider_sessions,
                    &provider_c,
                    Err(error),
                );
            }
            let error = serde_json::json!({
                "error": { "message": message, "type": "provider_error", "code": "stream_failed", "request_id": request_id_c }
            });
            yield Ok(Event::default().data(error.to_string()));
        } else {
            if let Some(error) = persist_error {
                tracing::error!(
                    request_id = %request_id_c,
                    idempotency_key = ?idempotency_key_c,
                    provider = %provider_c,
                    failure_category = persistence_failure_log_category(&error),
                    "conversation persistence failed after stream"
                );
                let error = serde_json::json!({
                    "error": { "message": "conversation could not be persisted", "type": "server_error", "code": "memory_persistence_failed" }
                });
                yield Ok(Event::default().data(error.to_string()));
                yield Ok(Event::default().data("[DONE]"));
                return;
            }
            if let Some(reference) = reference.as_deref() {
                let data = sse_completion_chunk(
                    &identity,
                    &response_model_c,
                    serde_json::json!({ "content": crate::response_ref::footer(reference) }),
                    None,
                );
                yield Ok(Event::default().data(data.to_string()));
            }
            let completion_tokens = estimate_tokens(&full);
            let mut finish = sse_completion_chunk(
                &identity,
                &response_model_c,
                serde_json::json!({}),
                Some("stop"),
            );
            finish["usage"] = serde_json::json!({
                "prompt_tokens": prompt_tokens_c,
                "completion_tokens": completion_tokens,
                "total_tokens": prompt_tokens_c + completion_tokens,
            });
            finish["x_usage_estimated"] = serde_json::json!(true);
            finish["x_request_id"] = serde_json::json!(request_id_c);
            if let Some(reference) = reference {
                finish["x_response_ref"] = serde_json::json!(reference);
            }
            yield Ok(Event::default().data(finish.to_string()));
        }
        yield Ok(Event::default().data("[DONE]"));
    };
    (headers, Sse::new(sse_stream)).into_response()
}
