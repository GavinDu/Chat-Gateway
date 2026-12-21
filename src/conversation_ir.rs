//! Provider-neutral conversation representation for #1992.
//!
//! Every chat request, JSON or SSE, is converted to this model at the API
//! boundary, validated here, and only then rendered to the gateway's
//! transcript form; client tool calls in an answer use the same [`ToolCall`].
//! This module is independent of browser/provider types. The existing store
//! remains the source of durable history, with its owner/turn fencing.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

use crate::memory::ChatMessage;

pub const CONVERSATION_IR_VERSION: u16 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    System,
    Developer,
    User,
    Assistant,
    Tool,
}

impl MessageRole {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "system" => Some(Self::System),
            "developer" => Some(Self::Developer),
            "user" => Some(Self::User),
            "assistant" => Some(Self::Assistant),
            "tool" => Some(Self::Tool),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Developer => "developer",
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ContentPart {
    Text {
        text: String,
    },
    /// Opaque reference only. Provider-specific bytes, URLs, DOM objects, and
    /// browser handles must not be embedded in the canonical conversation.
    ModalityReference {
        modality: String,
        reference: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
    /// Position within the assistant message; preserves parallel-call order.
    pub ordinal: u32,
}

impl ToolCall {
    /// Arguments in the OpenAI wire form: a JSON string. Arguments a client
    /// sent that were not JSON are kept as that exact text.
    pub(crate) fn arguments_json(&self) -> String {
        match &self.arguments {
            Value::String(text) => text.clone(),
            arguments => arguments.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolResultReference {
    /// The call this result answers. `None` for a legacy tool message that
    /// carries no id: it stays readable but is never associated by guess.
    #[serde(default)]
    pub call_id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Message {
    pub role: MessageRole,
    pub content: Vec<ContentPart>,
    #[serde(default)]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default)]
    pub tool_result: Option<ToolResultReference>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnBoundaryKind {
    Start,
    End,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TurnBoundary {
    /// Index of the message beginning/ending a turn.
    pub message_index: u32,
    pub kind: TurnBoundaryKind,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Conversation {
    pub version: u16,
    pub messages: Vec<Message>,
    #[serde(default)]
    pub boundaries: Vec<TurnBoundary>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationError {
    UnsupportedVersion,
    InvalidRole,
    InvalidBoundary,
    InvalidToolCallId,
    InvalidToolResultCallId,
    DuplicateToolCallId,
    InvalidToolName,
    InvalidToolCallOrder,
    ToolResultWithoutCall,
    DuplicateToolResult,
    ToolResultNameMismatch,
    ToolCallsOnNonAssistant,
    ToolResultOnNonTool,
}

impl std::fmt::Display for ValidationError {
    /// Fixed, content-free text that continues `messages[N]`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::UnsupportedVersion => ": unsupported conversation version",
            Self::InvalidRole => ".role is not supported",
            Self::InvalidBoundary => ": invalid turn boundary",
            Self::InvalidToolCallId => {
                ".tool_calls[].id must be a nonempty ASCII identifier of at most 128 bytes"
            }
            Self::InvalidToolResultCallId => {
                ".tool_call_id must be a nonempty ASCII identifier of at most 128 bytes"
            }
            Self::DuplicateToolCallId => ".tool_calls[].id duplicates an earlier tool call id",
            Self::InvalidToolName => ".tool_calls[].function.name is not a valid tool name",
            Self::InvalidToolCallOrder => ".tool_calls are not in a contiguous order",
            Self::ToolResultWithoutCall => {
                ".tool_call_id does not match an earlier assistant tool call"
            }
            Self::DuplicateToolResult => ".tool_call_id has more than one result",
            Self::ToolResultNameMismatch => ".name does not match tool_call_id",
            Self::ToolCallsOnNonAssistant => ".tool_calls is only valid on assistant messages",
            Self::ToolResultOnNonTool => ".tool_call_id is only valid on tool messages",
        })
    }
}

impl Conversation {
    pub fn new(messages: Vec<Message>, boundaries: Vec<TurnBoundary>) -> Self {
        Self {
            version: CONVERSATION_IR_VERSION,
            messages,
            boundaries,
        }
    }

    /// Lossless for the existing text-only persistence type. Unknown roles
    /// fail explicitly; this conversion does not fabricate tool IDs or
    /// modality references that the legacy store never retained.
    pub fn from_legacy(messages: &[ChatMessage]) -> Result<Self, ValidationError> {
        let mut canonical = Vec::with_capacity(messages.len());
        for message in messages {
            let role = MessageRole::parse(&message.role).ok_or(ValidationError::InvalidRole)?;
            canonical.push(Message {
                role,
                content: vec![ContentPart::Text {
                    text: message.content.clone(),
                }],
                tool_calls: Vec::new(),
                tool_result: None,
            });
        }
        Ok(Self::new(canonical, Vec::new()))
    }

    pub fn validate(&self) -> Result<(), ValidationError> {
        self.validate_at().map_err(|(_, error)| error)
    }

    /// Like [`Self::validate`], naming the message an error belongs to when
    /// it belongs to one, so the API can report its position.
    pub fn validate_at(&self) -> Result<(), (Option<usize>, ValidationError)> {
        self.validate_envelope().map_err(|error| (None, error))?;
        self.validate_messages()
    }

    fn validate_envelope(&self) -> Result<(), ValidationError> {
        if self.version != CONVERSATION_IR_VERSION {
            return Err(ValidationError::UnsupportedVersion);
        }
        // Boundaries are an ordered sequence of complete, non-overlapping
        // start/end pairs. A pair may cover a single message, but an end may
        // never appear first and a conversation may not end mid-turn.
        let mut expecting_start = true;
        let mut previous_index = None;
        for boundary in &self.boundaries {
            if boundary.message_index as usize >= self.messages.len()
                || previous_index.is_some_and(|previous| boundary.message_index < previous)
            {
                return Err(ValidationError::InvalidBoundary);
            }
            match boundary.kind {
                TurnBoundaryKind::Start if expecting_start => expecting_start = false,
                TurnBoundaryKind::End if !expecting_start => expecting_start = true,
                _ => return Err(ValidationError::InvalidBoundary),
            }
            previous_index = Some(boundary.message_index);
        }
        if !expecting_start {
            return Err(ValidationError::InvalidBoundary);
        }
        Ok(())
    }

    fn validate_messages(&self) -> Result<(), (Option<usize>, ValidationError)> {
        let mut calls: HashMap<&str, (&str, usize)> = HashMap::new();
        let mut results = HashSet::new();
        for (message_index, message) in self.messages.iter().enumerate() {
            if !message.tool_calls.is_empty() && message.role != MessageRole::Assistant {
                return Err((
                    Some(message_index),
                    ValidationError::ToolCallsOnNonAssistant,
                ));
            }
            if message.tool_result.is_some() && message.role != MessageRole::Tool {
                return Err((Some(message_index), ValidationError::ToolResultOnNonTool));
            }
            let mut previous_ordinal = None;
            for call in &message.tool_calls {
                if !valid_call_id(&call.id) {
                    return Err((Some(message_index), ValidationError::InvalidToolCallId));
                }
                if !crate::tool_calls::valid_tool_name(&call.name) {
                    return Err((Some(message_index), ValidationError::InvalidToolName));
                }
                let expected_ordinal = previous_ordinal.map_or(0, |previous| previous + 1);
                if call.ordinal != expected_ordinal {
                    return Err((Some(message_index), ValidationError::InvalidToolCallOrder));
                }
                previous_ordinal = Some(call.ordinal);
                if calls
                    .insert(call.id.as_str(), (call.name.as_str(), message_index))
                    .is_some()
                {
                    return Err((Some(message_index), ValidationError::DuplicateToolCallId));
                }
            }
            if let Some((result, call_id)) = message
                .tool_result
                .as_ref()
                .and_then(|result| Some((result, result.call_id.as_deref()?)))
            {
                if !valid_call_id(call_id) {
                    return Err((
                        Some(message_index),
                        ValidationError::InvalidToolResultCallId,
                    ));
                }
                let Some((call_name, call_index)) = calls.get(call_id) else {
                    return Err((Some(message_index), ValidationError::ToolResultWithoutCall));
                };
                if *call_index >= message_index {
                    return Err((Some(message_index), ValidationError::ToolResultWithoutCall));
                }
                if !results.insert(call_id) {
                    return Err((Some(message_index), ValidationError::DuplicateToolResult));
                }
                if result
                    .name
                    .as_deref()
                    .is_some_and(|name| name != *call_name)
                {
                    return Err((Some(message_index), ValidationError::ToolResultNameMismatch));
                }
            }
        }
        Ok(())
    }

    /// The gateway's text transcript of this conversation: tool calls and
    /// results take the fenced form of the tool protocol. This is the only
    /// place the canonical model is flattened; ids are not part of the text.
    /// Callers validate first; a modality reference has no text form.
    pub(crate) fn transcript(&self) -> Vec<ChatMessage> {
        self.messages
            .iter()
            .map(|message| {
                let text = message.text();
                let content = match message.role {
                    MessageRole::Assistant if !message.tool_calls.is_empty() => {
                        crate::tool_calls::render_assistant_turn(&text, &message.tool_calls)
                    }
                    MessageRole::Tool => {
                        crate::tool_calls::render_tool_result(self.result_tool_name(message), &text)
                    }
                    _ => text,
                };
                ChatMessage {
                    role: message.role.as_str().to_owned(),
                    content,
                }
            })
            .collect()
    }

    /// The tool a result belongs to: from its call, else its own name.
    fn result_tool_name<'a>(&'a self, message: &'a Message) -> Option<&'a str> {
        let result = message.tool_result.as_ref()?;
        result
            .call_id
            .as_deref()
            .and_then(|id| {
                self.messages
                    .iter()
                    .flat_map(|message| &message.tool_calls)
                    .find(|call| call.id == id)
                    .map(|call| call.name.as_str())
            })
            .or(result.name.as_deref())
    }
}

impl Message {
    pub(crate) fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|part| match part {
                ContentPart::Text { text } => Some(text.as_str()),
                ContentPart::ModalityReference { .. } => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn valid_call_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id.is_ascii()
        && !id.bytes().any(|byte| byte.is_ascii_control())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(role: MessageRole, value: &str) -> Message {
        Message {
            role,
            content: vec![ContentPart::Text {
                text: value.to_owned(),
            }],
            tool_calls: Vec::new(),
            tool_result: None,
        }
    }

    fn call(id: &str, name: &str, ordinal: u32) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: serde_json::json!({"n": ordinal}),
            ordinal,
        }
    }

    #[test]
    fn roles_and_text_are_preserved_from_legacy_messages() {
        let legacy = vec![
            ChatMessage {
                role: "system".into(),
                content: "rules".into(),
            },
            ChatMessage {
                role: "developer".into(),
                content: "policy".into(),
            },
            ChatMessage {
                role: "user".into(),
                content: "request".into(),
            },
            ChatMessage {
                role: "assistant".into(),
                content: "answer".into(),
            },
        ];
        let ir = Conversation::from_legacy(&legacy).unwrap();
        assert_eq!(ir.messages[0].role, MessageRole::System);
        assert_eq!(ir.messages[1].role, MessageRole::Developer);
        assert_eq!(ir.messages[2].role, MessageRole::User);
        assert_eq!(ir.messages[3].role, MessageRole::Assistant);
        assert_eq!(
            ir.messages[2].content,
            vec![ContentPart::Text {
                text: "request".into()
            }]
        );
        assert!(ir.validate().is_ok());
    }

    #[test]
    fn parallel_calls_keep_ordinals_and_allow_out_of_order_results() {
        let mut assistant = text(MessageRole::Assistant, "working");
        assistant.tool_calls = vec![call("c1", "read", 0), call("c2", "search", 1)];
        let mut first = text(MessageRole::Tool, "second result");
        first.tool_result = Some(ToolResultReference {
            call_id: Some("c2".into()),
            name: Some("search".into()),
        });
        let mut second = text(MessageRole::Tool, "first result");
        second.tool_result = Some(ToolResultReference {
            call_id: Some("c1".into()),
            name: Some("read".into()),
        });
        let ir = Conversation::new(
            vec![text(MessageRole::User, "go"), assistant, first, second],
            vec![
                TurnBoundary {
                    message_index: 0,
                    kind: TurnBoundaryKind::Start,
                },
                TurnBoundary {
                    message_index: 3,
                    kind: TurnBoundaryKind::End,
                },
            ],
        );
        assert!(ir.validate().is_ok());
        assert_eq!(
            ir.messages[1]
                .tool_calls
                .iter()
                .map(|call| call.ordinal)
                .collect::<Vec<_>>(),
            vec![0, 1]
        );
    }

    #[test]
    fn rejects_unknown_roles_and_tool_result_association_errors() {
        assert!(MessageRole::parse("function").is_none());
        let mut orphan = text(MessageRole::Tool, "orphan");
        orphan.tool_result = Some(ToolResultReference {
            call_id: Some("missing".into()),
            name: None,
        });
        assert_eq!(
            Conversation::new(vec![orphan], vec![]).validate(),
            Err(ValidationError::ToolResultWithoutCall)
        );

        let mut assistant = text(MessageRole::Assistant, "");
        assistant.tool_calls = vec![call("same", "read", 0), call("same", "read", 1)];
        assert_eq!(
            Conversation::new(vec![assistant], vec![]).validate(),
            Err(ValidationError::DuplicateToolCallId)
        );
    }

    #[test]
    fn rejects_duplicate_results_mismatched_names_and_bad_boundaries() {
        let mut assistant = text(MessageRole::Assistant, "");
        assistant.tool_calls = vec![call("c1", "read", 0)];
        let result = || {
            let mut message = text(MessageRole::Tool, "result");
            message.tool_result = Some(ToolResultReference {
                call_id: Some("c1".into()),
                name: Some("wrong".into()),
            });
            message
        };
        assert_eq!(
            Conversation::new(vec![assistant.clone(), result()], vec![]).validate(),
            Err(ValidationError::ToolResultNameMismatch)
        );
        let mut valid = result();
        valid.tool_result.as_mut().unwrap().name = Some("read".into());
        assert_eq!(
            Conversation::new(vec![assistant.clone(), valid.clone(), valid], vec![]).validate(),
            Err(ValidationError::DuplicateToolResult)
        );
        assert_eq!(
            Conversation::new(
                vec![assistant],
                vec![TurnBoundary {
                    message_index: 9,
                    kind: TurnBoundaryKind::End,
                }],
            )
            .validate(),
            Err(ValidationError::InvalidBoundary)
        );
    }

    #[test]
    fn legacy_conversion_rejects_unknown_roles_with_a_typed_error() {
        let legacy = vec![ChatMessage {
            role: "function".into(),
            content: "untrusted".into(),
        }];
        assert_eq!(
            Conversation::from_legacy(&legacy),
            Err(ValidationError::InvalidRole)
        );
    }

    #[test]
    fn turn_boundaries_must_be_ordered_complete_pairs() {
        let messages = vec![
            text(MessageRole::User, "first"),
            text(MessageRole::Assistant, "answer"),
            text(MessageRole::User, "second"),
        ];
        let valid = vec![
            TurnBoundary {
                message_index: 0,
                kind: TurnBoundaryKind::Start,
            },
            TurnBoundary {
                message_index: 1,
                kind: TurnBoundaryKind::End,
            },
            TurnBoundary {
                message_index: 2,
                kind: TurnBoundaryKind::Start,
            },
            TurnBoundary {
                message_index: 2,
                kind: TurnBoundaryKind::End,
            },
        ];
        assert!(Conversation::new(messages.clone(), valid)
            .validate()
            .is_ok());

        let invalid_sequences = vec![
            vec![TurnBoundary {
                message_index: 0,
                kind: TurnBoundaryKind::End,
            }],
            vec![TurnBoundary {
                message_index: 0,
                kind: TurnBoundaryKind::Start,
            }],
            vec![
                TurnBoundary {
                    message_index: 0,
                    kind: TurnBoundaryKind::Start,
                },
                TurnBoundary {
                    message_index: 1,
                    kind: TurnBoundaryKind::Start,
                },
            ],
            vec![
                TurnBoundary {
                    message_index: 2,
                    kind: TurnBoundaryKind::Start,
                },
                TurnBoundary {
                    message_index: 1,
                    kind: TurnBoundaryKind::End,
                },
            ],
        ];
        for boundaries in invalid_sequences {
            assert_eq!(
                Conversation::new(messages.clone(), boundaries).validate(),
                Err(ValidationError::InvalidBoundary)
            );
        }
    }

    #[test]
    fn modality_references_round_trip_without_provider_specific_payloads() {
        let ir = Conversation::new(
            vec![Message {
                role: MessageRole::User,
                content: vec![ContentPart::ModalityReference {
                    modality: "image".into(),
                    reference: "asset:opaque-1".into(),
                }],
                tool_calls: vec![],
                tool_result: None,
            }],
            vec![],
        );
        let encoded = serde_json::to_string(&ir).unwrap();
        let decoded: Conversation = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, ir);
    }

    #[test]
    fn rejects_non_contiguous_or_non_zero_tool_call_ordinals() {
        for ordinals in [vec![1], vec![0, 2], vec![0, 0]] {
            let mut assistant = text(MessageRole::Assistant, "working");
            assistant.tool_calls = ordinals
                .into_iter()
                .enumerate()
                .map(|(index, ordinal)| call(&format!("call_{index}"), "read", ordinal))
                .collect();
            assert_eq!(
                Conversation::new(vec![assistant], vec![]).validate(),
                Err(ValidationError::InvalidToolCallOrder)
            );
        }
    }

    #[test]
    fn rejects_tool_calls_and_results_on_the_wrong_roles() {
        let mut user_with_call = text(MessageRole::User, "request");
        user_with_call.tool_calls = vec![call("call_1", "read", 0)];
        assert_eq!(
            Conversation::new(vec![user_with_call], vec![]).validate(),
            Err(ValidationError::ToolCallsOnNonAssistant)
        );

        let mut assistant_with_result = text(MessageRole::Assistant, "answer");
        assistant_with_result.tool_result = Some(ToolResultReference {
            call_id: Some("call_1".into()),
            name: Some("read".into()),
        });
        assert_eq!(
            Conversation::new(vec![assistant_with_result], vec![]).validate(),
            Err(ValidationError::ToolResultOnNonTool)
        );
    }

    #[test]
    fn rejects_unsupported_ir_versions_before_interpreting_messages() {
        let mut ir = Conversation::new(vec![text(MessageRole::User, "hello")], vec![]);
        ir.version = CONVERSATION_IR_VERSION + 1;
        assert_eq!(ir.validate(), Err(ValidationError::UnsupportedVersion));
    }

    #[test]
    fn canonical_serialization_rejects_unknown_fields() {
        let encoded = serde_json::json!({
            "version": CONVERSATION_IR_VERSION,
            "messages": [{
                "role": "user",
                "content": [{"type": "text", "text": "hello"}],
                "tool_calls": [],
                "tool_result": null,
                "provider_dom": {"page": "must-not-leak"}
            }],
            "boundaries": []
        });
        assert!(serde_json::from_value::<Conversation>(encoded).is_err());
    }
}
