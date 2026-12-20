//! Provider-neutral conversation representation for #1992.
//!
//! This module is deliberately independent of browser/provider types. It is
//! an additive semantic model: existing persistence remains the source of
//! durable history until a separately reviewed migration preserves its
//! owner/turn fencing guarantees.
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolResultReference {
    pub call_id: String,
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
    DuplicateToolCallId,
    InvalidToolName,
    InvalidToolCallOrder,
    ToolResultWithoutCall,
    DuplicateToolResult,
    ToolResultNameMismatch,
    ToolCallsOnNonAssistant,
    ToolResultOnNonTool,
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

        let mut calls: HashMap<&str, (&str, usize)> = HashMap::new();
        let mut results = HashSet::new();
        for (message_index, message) in self.messages.iter().enumerate() {
            if !message.tool_calls.is_empty() && message.role != MessageRole::Assistant {
                return Err(ValidationError::ToolCallsOnNonAssistant);
            }
            if message.tool_result.is_some() && message.role != MessageRole::Tool {
                return Err(ValidationError::ToolResultOnNonTool);
            }
            let mut previous_ordinal = None;
            for call in &message.tool_calls {
                if call.id.is_empty()
                    || call.id.len() > 128
                    || !call.id.is_ascii()
                    || call.id.bytes().any(|byte| byte.is_ascii_control())
                {
                    return Err(ValidationError::InvalidToolCallId);
                }
                if call.name.is_empty()
                    || call.name.len() > 64
                    || !call.name.is_ascii()
                    || !call.name.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.')
                    })
                {
                    return Err(ValidationError::InvalidToolName);
                }
                let expected_ordinal = previous_ordinal.map_or(0, |previous| previous + 1);
                if call.ordinal != expected_ordinal {
                    return Err(ValidationError::InvalidToolCallOrder);
                }
                previous_ordinal = Some(call.ordinal);
                if calls
                    .insert(call.id.as_str(), (call.name.as_str(), message_index))
                    .is_some()
                {
                    return Err(ValidationError::DuplicateToolCallId);
                }
            }
            if let Some(result) = &message.tool_result {
                let Some((call_name, call_index)) = calls.get(result.call_id.as_str()) else {
                    return Err(ValidationError::ToolResultWithoutCall);
                };
                if *call_index >= message_index {
                    return Err(ValidationError::ToolResultWithoutCall);
                }
                if !results.insert(result.call_id.as_str()) {
                    return Err(ValidationError::DuplicateToolResult);
                }
                if result
                    .name
                    .as_deref()
                    .is_some_and(|name| name != *call_name)
                {
                    return Err(ValidationError::ToolResultNameMismatch);
                }
            }
        }
        Ok(())
    }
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
            call_id: "c2".into(),
            name: Some("search".into()),
        });
        let mut second = text(MessageRole::Tool, "first result");
        second.tool_result = Some(ToolResultReference {
            call_id: "c1".into(),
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
            call_id: "missing".into(),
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
                call_id: "c1".into(),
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
            call_id: "call_1".into(),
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
