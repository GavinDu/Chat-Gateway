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
        browser_setup,
        first_chunk,
        diagnostics,
        diagnostic_epoch,
        idle_timeout: idle_timeout_c,
        response_model: response_model_c,
        follow_up,
        tools,
        tool_nudge,
        ignored_parameters,
        include_usage,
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
        let mut accumulator = chat_service::ResponseAccumulator::new(provider_started_c);
        let completion_deadline =
            chat_service::completion_deadline(provider_started_c, completion_timeout_c);
        // Stall cutoff: absolute cap, tightening to last-content + idle once
        // the response starts flowing, so a silent provider stops holding its
        // exclusive slot long before the full provider timeout burns.
        let mut progress = chat_service::ProgressDeadline::new(completion_deadline, idle_timeout_c);
        let mut pending: Option<Result<chat_backend::ChatEvent, chat_backend::GatewayError>> = Some(Ok(first_chunk));
        // Answer text of earlier segments when a follow-up continued an
        // interrupted answer (#1951), and the separator still to emit
        // before the continuation's first text.
        let mut answered_before = String::new();
        let mut pending_separator: &'static str = "";
        let mut first_content_elapsed = None;
        let mut follow_ups_sent = 0u32;
        let collected = loop {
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
                        // A tool request's answer is held until it is
                        // complete: only then is it known to be a call
                        // (#1980). The accumulator keeps the text.
                        if tools.is_some() {
                            if done_after_delta {
                                break;
                            }
                            continue;
                        }
                        let content = if pending_separator.is_empty() {
                            content
                        } else {
                            format!("{}{content}", std::mem::take(&mut pending_separator))
                        };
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
            let mut segment = accumulator.finish();
            if first_content_elapsed.is_none() {
                first_content_elapsed = segment.first_event_elapsed;
            }
            // Earlier segments' text plus this one's, joined as emitted.
            let mut answered = std::mem::take(&mut answered_before);
            if !segment.content.is_empty() {
                answered.push_str(follow_up::separator(&answered));
                answered.push_str(&segment.content);
            }
            // An answer that stopped partway gets the configured follow-up;
            // its continuation streams on after the text already sent.
            if let (Some(error), Some(plan)) = (segment.error.as_ref(), follow_up.as_ref()) {
                if plan.applies(error, &answered, follow_ups_sent) {
                    follow_ups_sent += 1;
                    follow_up::record(&state_c, &request_id_c, &provider_c, follow_ups_sent, error, &answered);
                    match follow_up::send(&state_c, &provider_c, plan, &answered, diagnostics.correlation()).await {
                        Ok(events) => {
                            rx = events;
                            let started = Instant::now();
                            accumulator = chat_service::ResponseAccumulator::new(started);
                            progress = chat_service::ProgressDeadline::new(
                                chat_service::completion_deadline(started, plan.timeout),
                                idle_timeout_c,
                            );
                            pending_separator = follow_up::separator(&answered);
                            answered_before = answered;
                            continue;
                        }
                        Err(error) => segment.error = Some(error),
                    }
                }
            }
            segment.content = answered;
            segment.first_event_elapsed = first_content_elapsed;
            break segment;
        };
        // A tool request's answer is still held here. One that cannot
        // continue the client's work gets one corrective follow-up (#1984).
        let mut provider_tool_calls = collected.provider_tool_calls;
        let mut collected = collected;
        let mut nudged = false;
        let mut nudge_kept: Option<bool> = None;
        if let (None, Some(plan)) = (collected.error.as_ref(), tool_nudge.as_ref()) {
            if let Some(plan) = plan.nudge_for(tools.as_ref(), &collected.content, collected.provider_tool_calls) {
                follow_up::record_tool_nudge(&state_c, &request_id_c, &provider_c, collected.provider_tool_calls);
                match follow_up::send(&state_c, &provider_c, &plan, &collected.content, diagnostics.correlation()).await {
                    Ok(events) => {
                        let continued = state_c
                            .chat_service
                            .collect_with_idle_timeout(events, Instant::now(), plan.timeout, idle_timeout_c)
                            .await;
                        provider_tool_calls += continued.provider_tool_calls;
                        let merged = follow_up::merge_nudge(&plan, tools.as_ref(), &collected.content, &continued.content);
                        if continued.error.is_none() {
                            nudge_kept = Some(crate::tool_turn_memory::nudge_kept_loop(merged.is_some(), &continued.content));
                        }
                        if let (None, Some(merged)) = (continued.error, merged) {
                            collected.content = merged;
                            nudged = true;
                        }
                    }
                    Err(error) => {
                        tracing::warn!(request_id = %request_id_c, provider = %provider_c, error_kind = ?error.kind, "tool nudge could not be sent");
                    }
                }
            }
        }
        record_tool_turn(&state_c, &provider_c, tools.as_ref(), tool_nudge.is_some(), nudge_kept, &collected.content);
        let followed_up = follow_ups_sent > 0 || nudged;
        diagnostics.reducer_finished();
        super::record_browser_setup(
            &state_c.audit,
            &request_id_c,
            &provider_c,
            Some(&diagnostics.attempt_id().to_string()),
            browser_setup,
        )
        .await;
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
                provider_guard: &state_c.provider_guard,
                router: &state_c.router,
                diagnostic_epoch,
                request_id: &request_id_c,
                idempotency_key: idempotency_key_c.as_deref(),
                provider: &provider_c,
                stage: "sse_completion",
                reason: safe_backend_reason(Some(error.kind)),
                kind: Some(error.kind),
                provider_started: provider_started_c,
            });
        } else {
            diagnostics.audit_response(&full, followed_up);
        }
        let outcome = provider_gateway_error
            .is_none()
            .then(|| resolve_turn(
                tools.as_ref(),
                full.clone(),
                provider_tool_calls,
                &diagnostics,
                state_c.router.tool_usage(),
            ));
        let full = outcome.as_ref().map_or(full, |outcome| outcome.stored_turn());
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
        // A follow-up answered in a new provider chat: neither thread holds
        // this exact turn, so none is recorded for reuse.
        let thread_observation = if followed_up {
            None
        } else {
            thread_observation.and_then(|mut rx| rx.try_recv().ok())
        };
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
            let mut finish_reason = "stop";
            // Set whenever the stream had no error, which is this branch.
            let calls = outcome.as_ref().map_or(&[][..], |outcome| outcome.calls());
            if tools.is_some() {
                // The held answer goes out now: its text, then any calls.
                let text = outcome.as_ref().map_or("", |outcome| outcome.text());
                if !text.is_empty() {
                    let data = sse_completion_chunk(
                        &identity,
                        &response_model_c,
                        serde_json::json!({ "content": text }),
                        None,
                    );
                    yield Ok(Event::default().data(data.to_string()));
                }
                if !calls.is_empty() {
                    let data = sse_completion_chunk(
                        &identity,
                        &response_model_c,
                        serde_json::json!({
                            "tool_calls": crate::chat_render::tool_calls_json(calls, true)
                        }),
                        None,
                    );
                    yield Ok(Event::default().data(data.to_string()));
                    finish_reason = "tool_calls";
                }
            }
            if let Some(reference) = reference.as_deref().filter(|_| calls.is_empty()) {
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
                Some(finish_reason),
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
            if let Some(wire) = outcome
                .as_ref()
                .and_then(|outcome| outcome.wire(tools.is_some(), provider_tool_calls))
            {
                finish["x_gateway_outcome"] = wire;
            }
            if !ignored_parameters.is_empty() {
                finish["x_gateway_ignored_parameters"] = serde_json::json!(ignored_parameters);
            }
            let usage = finish["usage"].clone();
            yield Ok(Event::default().data(finish.to_string()));
            if include_usage {
                // OpenAI's form: one last chunk with no choices.
                let mut last = sse_completion_chunk(
                    &identity,
                    &response_model_c,
                    serde_json::json!({}),
                    None,
                );
                last["choices"] = serde_json::json!([]);
                last["usage"] = usage;
                yield Ok(Event::default().data(last.to_string()));
            }
        }
        yield Ok(Event::default().data("[DONE]"));
    };
    (headers, Sse::new(sse_stream)).into_response()
}
