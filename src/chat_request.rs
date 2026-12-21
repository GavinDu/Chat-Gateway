//! Fail-closed HTTP request validation shared by streaming and JSON chat.
//! Authentication owner identity and conversation IDs are resolved before
//! memory reads, routing, or backend dispatch.
use crate::{
    api::{api_error, validate_chat_req, ChatReq, ConversationMode},
    app_state::AuthKeyContext,
};
use axum::{
    extract::Extension,
    http::{HeaderMap, StatusCode},
    response::Response,
};

/// Only syntactically and semantically valid requests proceed to memory or
/// provider access. This same boundary applies to JSON and SSE requests.
pub(crate) struct PreparedChatRequest {
    pub(crate) req: ChatReq,
    pub(crate) owner_key_id: String,
    pub(crate) conversation_id: Option<String>,
}

pub(crate) fn prepare_chat_request(
    headers: &HeaderMap,
    auth_context: Option<&Extension<AuthKeyContext>>,
    body: Result<axum::body::Bytes, axum::extract::rejection::BytesRejection>,
) -> Result<PreparedChatRequest, Box<Response>> {
    // Bytes extraction happens before the handler; preserve the structured
    // OpenAI error envelope on oversized payloads.
    let body = body.map_err(|_| Box::new(oversized_chat_body_error()))?;
    let mut req = parse_and_validate_chat_req(&body).map_err(Box::new)?;
    let allowed_tools =
        auth_context.and_then(|Extension(context)| context.tool_allowlist.as_deref());
    select_tools(&mut req, allowed_tools).map_err(Box::new)?;
    let owner_key_id = auth_context
        .map(|Extension(context)| context.key_id.as_str())
        .unwrap_or("local")
        .to_owned();
    // Duplicate conversation IDs are ambiguous across reverse proxies and
    // HTTP stacks that disagree about first/last header precedence. Never
    // route or persist a turn using an arbitrarily selected identifier.
    if headers.get_all("X-Conversation-Id").iter().count() > 1 {
        return Err(Box::new(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "invalid_conversation_id",
            "X-Conversation-Id must appear at most once",
        )));
    }
    let conversation_id = match headers.get("X-Conversation-Id") {
        None => None,
        Some(value) => {
            let value = value.to_str().map_err(|_| {
                Box::new(api_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    "invalid_conversation_id",
                    "X-Conversation-Id must be a valid ASCII identifier",
                ))
            })?;
            if !valid_conversation_id(value) {
                return Err(Box::new(api_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    "invalid_conversation_id",
                    "X-Conversation-Id must be 8-128 ASCII letters, digits, '_' or '-'",
                )));
            }
            Some(value.to_owned())
        }
    };
    if req.conversation_mode == Some(ConversationMode::Canonical) && conversation_id.is_none() {
        return Err(Box::new(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "conversation_id_required",
            "canonical mode requires X-Conversation-Id",
        )));
    }
    Ok(PreparedChatRequest {
        req,
        owner_key_id,
        conversation_id,
    })
}

/// Reduce the offered tools to those this key may use and the catalog has
/// room for. Whole tools only: a schema is never shortened to fit.
#[allow(clippy::result_large_err)]
fn select_tools(req: &mut ChatReq, allowed: Option<&[String]>) -> Result<(), Response> {
    let Some(tools) = req.tool_set.take() else {
        return Ok(());
    };
    let (tools, selection) = tools.select(allowed, &req.messages).map_err(|message| {
        api_error(
            StatusCode::FORBIDDEN,
            "authentication_error",
            "tool_not_allowed",
            message,
        )
    })?;
    req.tool_set = tools;
    req.tool_selection = Some(selection);
    Ok(())
}

pub(crate) fn valid_conversation_id(value: &str) -> bool {
    (8..=128).contains(&value.len())
        && value.is_ascii()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub(crate) fn oversized_chat_body_error() -> Response {
    api_error(
        StatusCode::PAYLOAD_TOO_LARGE,
        "invalid_request_error",
        "request_too_large",
        "request body exceeds the 1 MiB limit",
    )
}

// Returning a ready-to-send Axum response keeps validation errors consistent at the handler boundary.
#[allow(clippy::result_large_err)]
fn parse_and_validate_chat_req(body: &[u8]) -> Result<ChatReq, Response> {
    let mut req = serde_json::from_slice::<ChatReq>(body).map_err(|error| {
        api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "invalid_json",
            format!("invalid or unsupported request field: {error}"),
        )
    })?;
    validate_chat_req(&req).map_err(|(code, message)| {
        api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            code,
            message,
        )
    })?;
    req.tool_set = crate::tool_calls::ToolSet::from_request(
        req.tools.as_ref(),
        req.tool_choice.as_ref(),
        req.parallel_tool_calls,
    )
    .map_err(|message| {
        api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "invalid_tools",
            message,
        )
    })?;
    Ok(req)
}

#[cfg(test)]
mod tests {
    use super::valid_conversation_id;

    #[test]
    fn conversation_id_accepts_ascii_boundaries() {
        assert!(valid_conversation_id("abcdefgh"));
        assert!(valid_conversation_id(&"a".repeat(128)));
        assert!(valid_conversation_id("ABC_123-xyz"));
    }

    #[test]
    fn conversation_id_rejects_invalid_lengths_and_characters() {
        assert!(!valid_conversation_id(""));
        assert!(!valid_conversation_id("abcdefg"));
        assert!(!valid_conversation_id(&"a".repeat(129)));
        assert!(!valid_conversation_id("abc/defghi"));
        assert!(!valid_conversation_id("abc.defghi"));
        assert!(!valid_conversation_id("abc defghi"));
        assert!(!valid_conversation_id("abc\\ndefghi"));
        assert!(!valid_conversation_id("abcédefghi"));
    }
}
