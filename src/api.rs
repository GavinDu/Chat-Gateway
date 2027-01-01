pub(crate) mod build_identity;
pub(crate) mod health;
pub(crate) mod models;
pub(crate) mod ops;

use crate::{
    chat_backend::Role,
    context,
    conversation_ir::{
        ContentPart, Conversation, Message as CanonicalMessage, MessageRole, ToolCall,
        ToolResultReference,
    },
    memory::ChatMessage,
};
use axum::{response::IntoResponse, Json};
use std::collections::HashMap;

#[derive(serde::Deserialize)]
pub(crate) struct ChatReq {
    pub(crate) model: String,
    #[serde(deserialize_with = "deserialize_chat_messages")]
    pub(crate) messages: Vec<ChatMessage>,
    #[serde(default)]
    pub(crate) stream: bool,
    #[serde(default)]
    pub(crate) temperature: Option<f32>,
    #[serde(default)]
    pub(crate) conversation_mode: Option<ConversationMode>,
    /// OpenAI function tools (#1980). The client runs them; see `tool_calls`.
    #[serde(default)]
    pub(crate) tools: Option<serde_json::Value>,
    #[serde(default)]
    pub(crate) tool_choice: Option<serde_json::Value>,
    #[serde(default)]
    pub(crate) parallel_tool_calls: Option<bool>,
    /// `{"include_usage": bool}`, streaming only.
    #[serde(default)]
    pub(crate) stream_options: Option<serde_json::Value>,
    /// Output limits standard clients always send. A browser provider has no
    /// such control and cutting a finished answer would lose text, so they
    /// are accepted and reported back as not applied.
    #[serde(default)]
    pub(crate) max_tokens: Option<u64>,
    #[serde(default)]
    pub(crate) max_completion_tokens: Option<u64>,
    /// How hard the model should think. Agent clients send it on every
    /// request (Hermes Agent: "medium" by default, #2322). A browser
    /// provider has no such control, so it is reported back as not applied.
    #[serde(default)]
    pub(crate) reasoning_effort: Option<serde_json::Value>,
    /// Validated tools of this request, set by request preparation.
    #[serde(skip)]
    pub(crate) tool_set: Option<crate::tool_calls::ToolSet>,
    /// How `tool_set` was reduced from the tools the client offered.
    #[serde(skip)]
    pub(crate) tool_selection: Option<crate::tool_calls::ToolSelection>,
    // Capture unknown OpenAI-style fields so validation can return a clear
    // unsupported_parameter error instead of misreporting them as malformed JSON.
    #[serde(flatten)]
    pub(crate) unsupported_fields: HashMap<String, serde_json::Value>,
}

impl ChatReq {
    /// Whether a streamed answer ends with OpenAI's usage chunk.
    pub(crate) fn include_usage(&self) -> bool {
        self.stream_options
            .as_ref()
            .and_then(|options| options.get("include_usage"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
    }

    /// Accepted parameters the gateway cannot apply.
    pub(crate) fn ignored_parameters(&self) -> Vec<&'static str> {
        [
            ("max_tokens", self.max_tokens.is_some()),
            (
                "max_completion_tokens",
                self.max_completion_tokens.is_some(),
            ),
            ("reasoning_effort", self.reasoning_effort.is_some()),
        ]
        .into_iter()
        .filter_map(|(name, sent)| sent.then_some(name))
        .collect()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ConversationMode {
    Canonical,
}

/// Browser adapters carry text only. Parsing directly into the persistence
/// type would silently discard OpenAI message fields, so every accepted field
/// is turned into transcript text here and anything else (refusal, audio,
/// function_call, ...) is rejected at the wire boundary. Tool calls and tool
/// results (#1980) become the fenced form the tool protocol uses.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct WireTextMessage {
    role: String,
    #[serde(default)]
    content: serde_json::Value,
    #[serde(default)]
    tool_calls: Option<Vec<WireToolCall>>,
    #[serde(default)]
    tool_call_id: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct WireToolCall {
    id: String,
    #[serde(rename = "type", default)]
    kind: Option<String>,
    function: WireFunctionCall,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct WireFunctionCall {
    name: String,
    #[serde(default)]
    arguments: Option<String>,
}

/// Separator placed between consecutive OpenAI text content parts. Clients
/// split parts at semantic boundaries (instructions vs. pasted file text), so
/// a bare concatenation could fuse two words; a newline keeps them apart
/// without inventing content.
const TEXT_PART_SEPARATOR: &str = "\n";

/// Accept `content` as a string or as an array made ONLY of
/// `{"type":"text","text":...}` parts (the OpenAI content-part shape many
/// clients send even for plain text). Any other part type (image_url,
/// input_audio, file, ...) or extra part field is rejected with its exact
/// position: the browser backends can only type text, so accepting it would
/// silently drop what the caller attached (epic #1815 #C).
fn wire_content_to_text(index: usize, content: serde_json::Value) -> Result<String, String> {
    match content {
        serde_json::Value::String(text) => Ok(text),
        serde_json::Value::Array(parts) => {
            let mut texts = Vec::with_capacity(parts.len());
            for (part_index, part) in parts.into_iter().enumerate() {
                let at = format!("messages[{index}].content[{part_index}]");
                let serde_json::Value::Object(mut part) = part else {
                    return Err(format!("{at} must be a content-part object"));
                };
                let part_type = match part.remove("type") {
                    Some(serde_json::Value::String(part_type)) => part_type,
                    _ => return Err(format!("{at}.type must be a string")),
                };
                if part_type != "text" {
                    return Err(format!(
                        "{at}: unsupported content part type '{part_type}'; \
                         only 'text' parts are supported by browser providers"
                    ));
                }
                let text = match part.remove("text") {
                    Some(serde_json::Value::String(text)) => text,
                    _ => return Err(format!("{at}.text must be a string")),
                };
                if let Some(field) = part.keys().next() {
                    return Err(format!("{at}: unsupported content part field '{field}'"));
                }
                texts.push(text);
            }
            Ok(texts.join(TEXT_PART_SEPARATOR))
        }
        _ => Err(format!(
            "messages[{index}].content must be a string or an array of text parts"
        )),
    }
}

fn deserialize_chat_messages<'de, D>(deserializer: D) -> Result<Vec<ChatMessage>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let messages = <Vec<WireTextMessage> as serde::Deserialize>::deserialize(deserializer)?;
    // An unknown role has no canonical form. Hand the messages on as they
    // are: `validate_chat_req` always rejects them with its typed error.
    if messages
        .iter()
        .any(|message| MessageRole::parse(&message.role).is_none())
    {
        return messages
            .into_iter()
            .enumerate()
            .map(|(index, message)| {
                Ok(ChatMessage {
                    content: wire_content_to_text(index, message.content)
                        .map_err(serde::de::Error::custom)?,
                    role: message.role,
                })
            })
            .collect();
    }
    let messages = messages
        .into_iter()
        .enumerate()
        .map(|(index, message)| wire_to_canonical(index, message).map_err(serde::de::Error::custom))
        .collect::<Result<Vec<_>, D::Error>>()?;
    let conversation = Conversation::new(messages, Vec::new());
    conversation.validate_at().map_err(|(index, error)| {
        serde::de::Error::custom(match index {
            Some(index) => format!("messages[{index}]{error}"),
            None => format!("messages{error}"),
        })
    })?;
    Ok(conversation.transcript())
}

/// One wire message in canonical form. Rules about the whole conversation
/// (call ids, result association, roles) belong to `Conversation::validate`.
fn wire_to_canonical(index: usize, message: WireTextMessage) -> Result<CanonicalMessage, String> {
    let WireTextMessage {
        role,
        content,
        tool_calls,
        tool_call_id,
        name,
    } = message;
    let role = MessageRole::parse(&role)
        .ok_or_else(|| format!("messages[{index}].role is not supported"))?;
    if tool_calls.is_some() && role != MessageRole::Assistant {
        return Err(format!(
            "messages[{index}].tool_calls is only valid on assistant messages"
        ));
    }
    if name
        .as_deref()
        .is_some_and(|name| !crate::tool_calls::valid_tool_name(name))
    {
        return Err(format!(
            "messages[{index}].name must be 1-64 letters, digits, '_', '-' or '.'"
        ));
    }
    let tool_calls = tool_calls.unwrap_or_default();
    let text = match content {
        // An assistant turn that only called tools has no content.
        serde_json::Value::Null if !tool_calls.is_empty() => String::new(),
        content => wire_content_to_text(index, content)?,
    };
    let text = match role {
        // Earlier answers come back with the gateway's response reference
        // appended; providers and conversation snapshots never see it.
        MessageRole::Assistant => crate::response_ref::strip_footer(&text).to_owned(),
        _ => text,
    };
    let tool_calls = tool_calls
        .into_iter()
        .enumerate()
        .map(|(call_index, call)| {
            if call.kind.as_deref().is_some_and(|kind| kind != "function") {
                return Err(format!(
                    "messages[{index}].tool_calls[{call_index}].type must be 'function'"
                ));
            }
            let arguments = call.function.arguments.unwrap_or_else(|| "{}".to_owned());
            Ok(ToolCall {
                id: call.id,
                name: call.function.name,
                arguments: serde_json::from_str(&arguments)
                    .unwrap_or(serde_json::Value::String(arguments)),
                ordinal: call_index as u32,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    let tool_result =
        (role == MessageRole::Tool || tool_call_id.is_some()).then_some(ToolResultReference {
            call_id: tool_call_id,
            name,
        });
    Ok(CanonicalMessage {
        role,
        content: vec![ContentPart::Text { text }],
        tool_calls,
        tool_result,
    })
}

/// Validate request semantics separately from JSON decoding so the contract
/// can be exercised without initializing browser-backed providers.
pub(crate) fn validate_chat_req(req: &ChatReq) -> Result<(), (&'static str, String)> {
    const MAX_MESSAGES: usize = crate::memory::MAX_COMPACT_CHAT_MESSAGES;
    const MAX_MESSAGE_BYTES: usize = 128 * 1024;
    const MAX_TOTAL_CONTENT_BYTES: usize = 512 * 1024;
    const MAX_MODEL_ID_BYTES: usize = 256;

    if req.model.trim().is_empty() {
        return Err(("model_required", "model must not be empty".to_string()));
    }
    // The caller-controlled model name is also rendered in OpenAI response
    // metadata and provider headers. Reject control characters and oversized
    // identifiers before routing or touching a browser-backed provider.
    if req.model.len() > MAX_MODEL_ID_BYTES || req.model.chars().any(char::is_control) {
        return Err((
            "invalid_model",
            "model must be at most 256 bytes and contain no control characters".to_string(),
        ));
    }
    if req.messages.is_empty() {
        return Err((
            "messages_required",
            "messages must contain at least one message".to_string(),
        ));
    }
    if req.messages.len() > MAX_MESSAGES {
        return Err((
            "too_many_messages",
            format!("messages may contain at most {MAX_MESSAGES} entries"),
        ));
    }
    // The rendered conversation wrapper is nonempty even when every actual
    // message is blank. Reject an empty payload before provider admission;
    // otherwise an empty request can be sent to a live browser session.
    if !req
        .messages
        .iter()
        .any(|message| !message.content.trim().is_empty())
    {
        return Err((
            "empty_prompt",
            "at least one message must contain non-whitespace text".to_string(),
        ));
    }
    let mut total_content_bytes = 0usize;
    let newest = req.messages.len() - 1;
    for (index, message) in req.messages.iter().enumerate() {
        // Only the newest message is always pasted into the provider; older
        // turns are cut to the memory token budget before any provider sees
        // them. Capping every turn rejected OpenCode's whole-history
        // compaction over one old oversized message (#1928). The total cap
        // below still bounds the request.
        if index == newest && message.content.len() > MAX_MESSAGE_BYTES {
            return Err((
                "message_too_large",
                format!("messages[{index}].content exceeds the {MAX_MESSAGE_BYTES}-byte limit"),
            ));
        }
        total_content_bytes = total_content_bytes.saturating_add(message.content.len());
        if total_content_bytes > MAX_TOTAL_CONTENT_BYTES {
            return Err((
                "request_content_too_large",
                format!(
                    "combined message content exceeds the {MAX_TOTAL_CONTENT_BYTES}-byte limit"
                ),
            ));
        }
        if Role::from_wire(&message.role).is_none() {
            return Err((
                "invalid_message_role",
                format!("messages[{index}].role '{}' is not supported", message.role),
            ));
        }
    }
    if req.temperature.is_some() {
        return Err((
            "unsupported_parameter",
            "temperature is not supported by the current browser-backed adapters".to_string(),
        ));
    }
    if let Some(options) = req.stream_options.as_ref().filter(|value| !value.is_null()) {
        let supported = options.as_object().is_some_and(|options| {
            options
                .iter()
                .all(|(name, value)| name == "include_usage" && value.is_boolean())
        });
        if !supported {
            return Err((
                "unsupported_parameter",
                "stream_options supports only a boolean include_usage".to_string(),
            ));
        }
        if !req.stream {
            return Err((
                "invalid_stream_options",
                "stream_options is only valid with stream: true".to_string(),
            ));
        }
    }
    if req.max_tokens == Some(0) || req.max_completion_tokens == Some(0) {
        return Err((
            "invalid_max_tokens",
            "max_tokens and max_completion_tokens must be at least 1".to_string(),
        ));
    }
    if req
        .reasoning_effort
        .as_ref()
        .is_some_and(|effort| !effort.is_string())
    {
        return Err((
            "invalid_reasoning_effort",
            "reasoning_effort must be a string".to_string(),
        ));
    }
    if !req.unsupported_fields.is_empty() {
        let mut fields = req.unsupported_fields.keys().cloned().collect::<Vec<_>>();
        fields.sort();
        return Err((
            "unsupported_parameter",
            format!("unsupported request parameter(s): {}", fields.join(", ")),
        ));
    }
    if req.conversation_mode == Some(ConversationMode::Canonical) {
        let valid_turn = req
            .messages
            .split_last()
            .is_some_and(|(user, instructions)| {
                user.role == "user"
                    && !user.content.trim().is_empty()
                    && instructions
                        .iter()
                        .all(|message| matches!(message.role.as_str(), "system" | "developer"))
            });
        if !valid_turn {
            return Err((
                "invalid_canonical_turn",
                "canonical mode requires one current user message, preceded only by optional system or developer instructions".to_string(),
            ));
        }
    }
    Ok(())
}

pub(crate) fn estimate_tokens(text: &str) -> u64 {
    // Share the same conservative estimator used by context budgeting.
    context::estimate_message_tokens(text) as u64
}

pub(crate) fn add_gateway_headers(
    headers: &mut axum::http::HeaderMap,
    provider: &str,
    model: &str,
) {
    if let Ok(value) = axum::http::HeaderValue::from_bytes(provider.as_bytes()) {
        headers.insert("X-Gateway-Provider", value);
    }
    if let Ok(value) = axum::http::HeaderValue::from_bytes(model.as_bytes()) {
        headers.insert("X-Gateway-Model", value);
    }
}

pub(crate) fn api_error(
    status: axum::http::StatusCode,
    error_type: &str,
    code: &str,
    message: impl Into<String>,
) -> axum::response::Response {
    (
        status,
        Json(serde_json::json!({
            "error": {
                "message": message.into(),
                "type": error_type,
                "code": code,
            }
        })),
    )
        .into_response()
}

#[cfg(test)]
mod wire_chat_message_contract_tests {
    use super::ChatReq;

    #[test]
    fn canonical_text_messages_across_supported_roles_still_deserialize() {
        let request: ChatReq = serde_json::from_value(serde_json::json!({
            "model": "auto",
            "messages": [
                {"role": "system", "content": "instructions"},
                {"role": "developer", "content": "guidance"},
                {"role": "user", "content": "hello"},
                {"role": "assistant", "content": "hi"},
                {"role": "tool", "content": "plain text result"}
            ]
        }))
        .unwrap();
        assert_eq!(request.messages.len(), 5);
        assert_eq!(request.messages[2].content, "hello");
    }

    #[test]
    fn rejects_message_metadata_that_cannot_be_preserved_by_browser_backend() {
        for (field, value) in [
            ("refusal", serde_json::json!("no")),
            (
                "function_call",
                serde_json::json!({"name": "go", "arguments": "{}"}),
            ),
            ("audio", serde_json::json!({"id": "a"})),
        ] {
            let mut request = serde_json::json!({
                "model": "auto",
                "messages": [{"role": "assistant", "content": "text"}]
            });
            request["messages"][0]
                .as_object_mut()
                .unwrap()
                .insert(field.to_owned(), value);
            let error = serde_json::from_value::<ChatReq>(request)
                .err()
                .expect("unsupported message attributes must not vanish");
            assert!(
                error.to_string().contains(field),
                "missing unsupported field name {field}"
            );
        }
    }

    #[test]
    fn accepts_text_only_content_parts_as_plain_text() {
        let request = serde_json::json!({
            "model": "auto",
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "Summarize this file:"},
                    {"type": "text", "text": "fn main() {}"}
                ]
            }]
        });
        let request = serde_json::from_value::<ChatReq>(request).unwrap();
        assert_eq!(
            request.messages[0].content,
            "Summarize this file:\nfn main() {}"
        );
    }

    // Amended from `rejects_multimodal_content_instead_of_flattening_it_into_text`
    // (epic #1815 #C): a text-only part array is not multimodal and carries
    // nothing a browser provider cannot type, so it is accepted above. Every
    // non-text part is still rejected, never flattened or dropped, and the
    // error names the exact part so the caller can see what was refused.
    #[test]
    fn rejects_multimodal_content_instead_of_flattening_it_into_text() {
        for (part, expected) in [
            (
                serde_json::json!({"type": "image_url", "image_url": {"url": "https://example.test/a.png"}}),
                "messages[0].content[1]: unsupported content part type 'image_url'",
            ),
            (
                serde_json::json!({"type": "file", "file": {"filename": "notes.txt"}}),
                "messages[0].content[1]: unsupported content part type 'file'",
            ),
            (
                serde_json::json!({"type": "input_audio", "input_audio": {"data": "", "format": "wav"}}),
                "messages[0].content[1]: unsupported content part type 'input_audio'",
            ),
            (
                serde_json::json!({"type": "text", "text": "x", "cache_control": {"type": "ephemeral"}}),
                "messages[0].content[1]: unsupported content part field 'cache_control'",
            ),
            (
                serde_json::json!({"type": "text", "text": 7}),
                "messages[0].content[1].text must be a string",
            ),
            (
                serde_json::json!("bare string part"),
                "messages[0].content[1] must be a content-part object",
            ),
        ] {
            let request = serde_json::json!({
                "model": "auto",
                "messages": [{
                    "role": "user",
                    "content": [{"type": "text", "text": "hello"}, part]
                }]
            });
            let error = serde_json::from_value::<ChatReq>(request)
                .err()
                .expect("non-text content must be refused, not flattened");
            assert!(
                error.to_string().contains(expected),
                "expected {expected:?}, got {error}"
            );
        }
        for content in [
            serde_json::json!(null),
            serde_json::json!({"text": "x"}),
            serde_json::json!(3),
        ] {
            let request = serde_json::json!({
                "model": "auto",
                "messages": [{"role": "user", "content": content}]
            });
            let error = serde_json::from_value::<ChatReq>(request).err().unwrap();
            assert!(error
                .to_string()
                .contains("messages[0].content must be a string or an array of text parts"));
        }
    }

    #[test]
    fn rejects_oversized_or_control_character_model_identifiers() {
        for model in [
            "m".repeat(257),
            "chatgpt/\r\nX-Injected: yes".to_owned(),
            "claude/\u{0000}".to_owned(),
        ] {
            let request: ChatReq = serde_json::from_value(serde_json::json!({
                "model": model,
                "messages": [{"role": "user", "content": "hello"}]
            }))
            .unwrap();
            let error = super::validate_chat_req(&request).unwrap_err();
            assert_eq!(error.0, "invalid_model");
        }
    }

    #[test]
    fn accepts_normal_provider_model_ids_and_enforces_utf8_byte_bound() {
        for model in [
            "auto".to_owned(),
            "chatgpt/gpt-4o".to_owned(),
            "claude/sonnet-4.5".to_owned(),
            "m".repeat(256),
        ] {
            let request: ChatReq = serde_json::from_value(serde_json::json!({
                "model": model,
                "messages": [{"role": "user", "content": "hello"}]
            }))
            .unwrap();
            assert!(super::validate_chat_req(&request).is_ok());
        }
        let request: ChatReq = serde_json::from_value(serde_json::json!({
            "model": "é".repeat(129),
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .unwrap();
        assert_eq!(
            super::validate_chat_req(&request).unwrap_err().0,
            "invalid_model"
        );
    }

    #[test]
    fn rejects_all_empty_or_whitespace_chat_messages_before_provider_dispatch() {
        for messages in [
            serde_json::json!([{"role": "user", "content": ""}]),
            serde_json::json!([
                {"role": "system", "content": " \t"},
                {"role": "user", "content": "\n"}
            ]),
        ] {
            let request: ChatReq = serde_json::from_value(serde_json::json!({
                "model": "auto",
                "messages": messages
            }))
            .unwrap();
            assert_eq!(
                super::validate_chat_req(&request).unwrap_err().0,
                "empty_prompt"
            );
        }
    }

    #[test]
    fn mixed_empty_history_and_nonempty_current_turn_remain_supported() {
        let request: ChatReq = serde_json::from_value(serde_json::json!({
            "model": "auto",
            "messages": [
                {"role": "system", "content": ""},
                {"role": "assistant", "content": " \t"},
                {"role": "user", "content": "A real request"}
            ]
        }))
        .unwrap();
        assert!(super::validate_chat_req(&request).is_ok());
    }

    #[test]
    fn typed_roles_accept_only_exact_supported_wire_values() {
        for role in ["system", "developer", "user", "assistant", "tool"] {
            let request: ChatReq = serde_json::from_value(serde_json::json!({
                "model": "auto",
                "messages": [{"role": role, "content": "hello"}]
            }))
            .unwrap();
            assert!(super::validate_chat_req(&request).is_ok(), "{role}");
        }
        for role in ["User", "assistant ", "function", ""] {
            let request: ChatReq = serde_json::from_value(serde_json::json!({
                "model": "auto",
                "messages": [{"role": role, "content": "hello"}]
            }))
            .unwrap();
            let error = super::validate_chat_req(&request).unwrap_err();
            assert_eq!(error.0, "invalid_message_role", "{role}");
        }
    }
}

#[cfg(test)]
mod tool_call_association_contract_tests {
    use super::ChatReq;
    use serde_json::json;

    fn request(messages: serde_json::Value) -> Result<ChatReq, serde_json::Error> {
        serde_json::from_value(json!({ "model": "auto", "messages": messages }))
    }

    #[test]
    fn tool_result_resolves_to_the_exact_prior_call_id() {
        let parsed = request(json!([
            {"role":"assistant","content":null,"tool_calls":[
                {"id":"call_read","type":"function","function":{"name":"read","arguments":"{}"}},
                {"id":"call_list","type":"function","function":{"name":"list","arguments":"{}"}}
            ]},
            {"role":"tool","tool_call_id":"call_list","content":"listing"},
            {"role":"tool","tool_call_id":"call_read","content":"file"}
        ]))
        .unwrap();
        assert!(parsed.messages[1]
            .content
            .starts_with("Result of tool `list`:"));
        assert!(parsed.messages[2]
            .content
            .starts_with("Result of tool `read`:"));
    }

    #[test]
    fn rejects_tool_results_without_a_matching_prior_call() {
        let error = request(json!([
            {"role":"tool","tool_call_id":"call_missing","content":"result"}
        ]))
        .err()
        .expect("invalid tool transcript must be rejected");
        assert!(error
            .to_string()
            .contains("does not match an earlier assistant tool call"));
    }

    #[test]
    fn rejects_duplicate_call_ids_and_duplicate_results() {
        let duplicate_calls = request(json!([
            {"role":"assistant","content":null,"tool_calls":[
                {"id":"call_same","type":"function","function":{"name":"read","arguments":"{}"}},
                {"id":"call_same","type":"function","function":{"name":"list","arguments":"{}"}}
            ]}
        ]))
        .err()
        .expect("invalid tool transcript must be rejected");
        assert!(duplicate_calls
            .to_string()
            .contains("duplicates an earlier tool call id"));

        let duplicate_results = request(json!([
            {"role":"assistant","content":null,"tool_calls":[
                {"id":"call_once","type":"function","function":{"name":"read","arguments":"{}"}}
            ]},
            {"role":"tool","tool_call_id":"call_once","content":"first"},
            {"role":"tool","tool_call_id":"call_once","content":"second"}
        ]))
        .err()
        .expect("invalid tool transcript must be rejected");
        assert!(duplicate_results
            .to_string()
            .contains("more than one result"));
    }

    #[test]
    fn rejects_result_name_that_conflicts_with_its_call_id() {
        let error = request(json!([
            {"role":"assistant","content":null,"tool_calls":[
                {"id":"call_read","type":"function","function":{"name":"read","arguments":"{}"}}
            ]},
            {"role":"tool","tool_call_id":"call_read","name":"write","content":"result"}
        ]))
        .err()
        .expect("invalid tool transcript must be rejected");
        assert!(error
            .to_string()
            .contains("name does not match tool_call_id"));
    }

    #[test]
    fn rejects_empty_tool_result_call_ids() {
        let error = request(json!([
            {"role":"assistant","content":null,"tool_calls":[
                {"id":"call_read","type":"function","function":{"name":"read","arguments":"{}"}}
            ]},
            {"role":"tool","tool_call_id":"","content":"result"}
        ]))
        .err()
        .expect("tool result without a valid call id must be rejected");
        assert!(error
            .to_string()
            .contains("tool_call_id must be a nonempty ASCII identifier"));
    }

    #[test]
    fn legacy_results_and_non_json_arguments_keep_their_text() {
        let req = request(serde_json::json!([
            {"role": "user", "content": "go"},
            {"role": "tool", "name": "read", "content": "named"},
            {"role": "tool", "content": "bare"},
            {"role": "assistant", "content": null, "tool_calls": [{
                "id": "c1", "type": "function",
                "function": {"name": "read", "arguments": "not json"}}]},
        ]))
        .unwrap();
        assert_eq!(req.messages[1].content, "Result of tool `read`:\nnamed");
        assert_eq!(req.messages[2].content, "Tool result:\nbare");
        assert_eq!(
            req.messages[3].content,
            "```tool_call\n{\"name\":\"read\",\"arguments\":\"not json\"}\n```"
        );
    }

    #[test]
    fn rejects_empty_or_oversized_call_ids() {
        for id in [String::new(), "x".repeat(129)] {
            let error = request(json!([
                {"role":"assistant","content":null,"tool_calls":[
                    {"id":id,"type":"function","function":{"name":"read","arguments":"{}"}}
                ]}
            ]))
            .err()
            .expect("invalid tool transcript must be rejected");
            assert!(error
                .to_string()
                .contains("id must be a nonempty ASCII identifier"));
        }
    }
}
