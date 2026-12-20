//! Wire-format rendering of OpenAI-compatible JSON/SSE completions.
//!
//! Both transports share identity, provider headers and usage math; the
//! request handler remains responsible for success and persistence semantics.
use axum::http::HeaderMap;

use crate::api::{add_gateway_headers, estimate_tokens};

/// One completion owns one identity, independently of its conversation.
/// Reuse this value for every event in a streamed response.
pub(crate) struct CompletionIdentity {
    id: String,
    created: i64,
}

impl CompletionIdentity {
    pub(crate) fn new() -> Self {
        Self {
            id: format!("chatcmpl-{}", uuid::Uuid::new_v4()),
            created: chrono::Utc::now().timestamp(),
        }
    }
}

/// Keep JSON and SSE response headers in one place so the two transports
/// cannot silently diverge on conversation identity and provider metadata.
pub(crate) fn completion_response_headers(
    conversation_id: &str,
    provider: &str,
    provider_model: &str,
    streaming: bool,
) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("X-Conversation-Id", conversation_id.parse().unwrap());
    if streaming {
        headers.insert("Content-Type", "text/event-stream".parse().unwrap());
        headers.insert("Cache-Control", "no-cache".parse().unwrap());
        headers.insert("X-Accel-Buffering", "no".parse().unwrap());
    }
    add_gateway_headers(&mut headers, provider, provider_model);
    headers
}

/// Render the common OpenAI SSE chunk envelope once for role, content and
/// terminal deltas. Keeping identity and creation metadata in one place
/// prevents transport-specific edits from changing only one chunk shape.
pub(crate) fn sse_completion_chunk(
    identity: &CompletionIdentity,
    model: &str,
    delta: serde_json::Value,
    finish_reason: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "id": identity.id,
        "object": "chat.completion.chunk",
        "created": identity.created,
        "model": model,
        "choices": [{ "delta": delta, "index": 0, "finish_reason": finish_reason }],
    })
}

/// Pure response construction: the live handler controls persistence and
/// success metrics, while this helper only renders the OpenAI JSON envelope.
/// `request_id` is the gateway-generated `x-request-id` for this HTTP
/// request, so the body carries the same correlation ID as the logs.
pub(crate) fn json_completion_body(
    identity: &CompletionIdentity,
    conversation_id: &str,
    request_id: &str,
    model: &str,
    content: &str,
    prompt_tokens: u64,
) -> serde_json::Value {
    let completion_tokens = estimate_tokens(content);
    serde_json::json!({
        "id": identity.id,
        "object": "chat.completion",
        "created": identity.created,
        "model": model,
        "choices": [{ "message": { "role": "assistant", "content": content }, "finish_reason": "stop", "index": 0 }],
        "usage": {
            "prompt_tokens": prompt_tokens,
            "completion_tokens": completion_tokens,
            "total_tokens": prompt_tokens + completion_tokens
        },
        "x_usage_estimated": true,
        "conversation_id": conversation_id,
        "x_request_id": request_id,
    })
}

/// OpenAI `tool_calls` entries; `with_index` adds the per-call index that
/// streamed deltas carry.
pub(crate) fn tool_calls_json(
    calls: &[crate::tool_calls::ToolCall],
    with_index: bool,
) -> serde_json::Value {
    serde_json::Value::Array(
        calls
            .iter()
            .enumerate()
            .map(|(index, call)| {
                let mut entry = serde_json::json!({
                    "id": call.id,
                    "type": "function",
                    "function": { "name": call.name, "arguments": call.arguments_json() },
                });
                if with_index {
                    entry["index"] = serde_json::json!(index);
                }
                entry
            })
            .collect(),
    )
}

/// Turn a text completion body into a tool-call completion (#1980).
pub(crate) fn into_tool_calls_body(
    mut body: serde_json::Value,
    text: &str,
    calls: &[crate::tool_calls::ToolCall],
) -> serde_json::Value {
    let message = &mut body["choices"][0]["message"];
    message["content"] = if text.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::json!(text)
    };
    message["tool_calls"] = tool_calls_json(calls, false);
    body["choices"][0]["finish_reason"] = serde_json::json!("tool_calls");
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transports_preserve_the_completion_timestamp_instead_of_sampling_each_event() {
        let identity = CompletionIdentity {
            id: "chatcmpl-synthetic".to_owned(),
            created: 1,
        };
        let json = json_completion_body(
            &identity,
            "conversation_a",
            "request-123",
            "model",
            "answer",
            1,
        );
        let sse = sse_completion_chunk(&identity, "model", serde_json::json!({}), Some("stop"));
        assert_eq!(json["created"], 1);
        assert_eq!(sse["created"], 1);
        assert_eq!(json["id"], sse["id"]);
    }
}
