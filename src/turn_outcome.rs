//! Provider-neutral result of one provider turn (#1995).
//!
//! Every finished answer and every failed attempt is classified here once.
//! JSON and SSE render the same value, and the audit records its label, so
//! the two transports cannot disagree on what a turn was.
use crate::{
    chat_backend::GatewayErrorKind,
    conversation_ir::ToolCall,
    tool_calls::{ToolReply, ToolSet},
};

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum TurnOutcome {
    FinalAnswer(String),
    /// Calls of client tools, for the client to run.
    ClientToolCalls {
        text: String,
        calls: Vec<ToolCall>,
        repaired: bool,
    },
    /// A text answer to a tool request during which the provider ran its own
    /// tools or connectors. Never a client tool call.
    ProviderSideToolActivity {
        text: String,
    },
    /// A tool call that is not a valid call of an offered tool. The text is
    /// delivered as text and never as a call; the reason is a fixed label.
    MalformedOutput {
        text: String,
        reason: &'static str,
    },
    /// The provider declined. Terminal for that provider.
    ProviderRefusal,
    UnsupportedCapability,
    /// The provider could not take the turn: session, challenge, no capacity.
    ProviderUnavailable,
    TransportFailure,
    /// The prompt may already have been delivered. Never sent again.
    AmbiguousDelivery,
    /// Not a provider result: the gateway or the request itself failed.
    GatewayFailure,
}

impl TurnOutcome {
    /// Classify a finished answer. Without offered tools the answer is
    /// always plain text, whatever it contains.
    pub(crate) fn from_answer(
        tools: Option<&ToolSet>,
        answer: String,
        provider_tool_calls: u32,
    ) -> Self {
        let Some(tools) = tools else {
            return Self::FinalAnswer(answer);
        };
        match tools.parse_reply(&answer) {
            ToolReply::Calls {
                text,
                calls,
                repaired,
            } => Self::ClientToolCalls {
                text,
                calls,
                repaired,
            },
            ToolReply::Invalid { reason } => Self::MalformedOutput {
                text: answer,
                reason,
            },
            ToolReply::Text if provider_tool_calls > 0 => {
                Self::ProviderSideToolActivity { text: answer }
            }
            ToolReply::Text => Self::FinalAnswer(answer),
        }
    }

    /// Classify a failed attempt. `admitted` says the provider had already
    /// accepted the turn: a timeout then leaves delivery unknown (#1880).
    /// Exhaustive on purpose: a new error kind must be given a meaning here.
    pub(crate) fn from_error(kind: GatewayErrorKind, admitted: bool) -> Self {
        use GatewayErrorKind as Kind;
        match kind {
            Kind::ProviderRefused => Self::ProviderRefusal,
            Kind::DeliveryUnknown => Self::AmbiguousDelivery,
            Kind::Timeout if admitted => Self::AmbiguousDelivery,
            Kind::UnsupportedOutput | Kind::ProviderInputRejected => Self::UnsupportedCapability,
            Kind::ProviderBusy
            | Kind::ProviderUsageLimited
            | Kind::ProviderAccessDenied
            | Kind::SessionExpired
            | Kind::Challenge
            | Kind::ProviderAssetBlocked
            | Kind::ProviderDocumentDenied
            | Kind::SendNotReady
            | Kind::ProviderBlocked => Self::ProviderUnavailable,
            Kind::Timeout | Kind::ProviderFailure | Kind::BackendUnavailable => {
                Self::TransportFailure
            }
            Kind::InvalidRequest | Kind::ModelNotFound | Kind::Memory => Self::GatewayFailure,
        }
    }

    /// Stable, content-free name used in responses and audit spans.
    pub(crate) fn label(&self) -> &'static str {
        match self {
            Self::FinalAnswer(_) => "final_answer",
            Self::ClientToolCalls { .. } => "client_tool_calls",
            Self::ProviderSideToolActivity { .. } => "provider_side_tool_activity",
            Self::MalformedOutput { .. } => "malformed_output",
            Self::ProviderRefusal => "provider_refusal",
            Self::UnsupportedCapability => "unsupported_capability",
            Self::ProviderUnavailable => "provider_unavailable",
            Self::TransportFailure => "transport_failure",
            Self::AmbiguousDelivery => "ambiguous_delivery",
            Self::GatewayFailure => "gateway_failure",
        }
    }

    /// The answer text for the client, without any tool call.
    pub(crate) fn text(&self) -> &str {
        match self {
            Self::FinalAnswer(text)
            | Self::ClientToolCalls { text, .. }
            | Self::ProviderSideToolActivity { text }
            | Self::MalformedOutput { text, .. } => text,
            _ => "",
        }
    }

    /// Client tool calls; empty for every other outcome.
    pub(crate) fn calls(&self) -> &[ToolCall] {
        match self {
            Self::ClientToolCalls { calls, .. } => calls,
            _ => &[],
        }
    }

    /// The assistant turn as the gateway stores it: the same transcript form
    /// a client's replayed history is rendered to.
    pub(crate) fn stored_turn(&self) -> String {
        match self {
            Self::ClientToolCalls { text, calls, .. } => {
                crate::tool_calls::render_assistant_turn(text, calls)
            }
            _ => self.text().to_owned(),
        }
    }

    /// `x_gateway_outcome` of a completion. Present on tool requests and
    /// whenever the provider ran its own tools, so a client can see that
    /// something may have happened on the provider account (#1872).
    pub(crate) fn wire(
        &self,
        tools_offered: bool,
        provider_tool_calls: u32,
    ) -> Option<serde_json::Value> {
        if !tools_offered && provider_tool_calls == 0 {
            return None;
        }
        let mut wire = serde_json::json!({
            "outcome": self.label(),
            "provider_tool_calls": provider_tool_calls,
        });
        if let Self::MalformedOutput { reason, .. } = self {
            wire["reason"] = serde_json::json!(reason);
        }
        Some(wire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tools() -> ToolSet {
        ToolSet::from_request(
            Some(&json!([{"type": "function", "function": {"name": "bash"}}])),
            None,
            None,
        )
        .unwrap()
        .unwrap()
    }

    const CALL: &str =
        "Checking.\n```tool_call\n{\"name\":\"bash\",\"arguments\":{\"command\":\"ls\"}}\n```";

    #[test]
    fn finished_answers_map_to_distinct_outcomes() {
        let tools = tools();
        let classify = |answer: &str, provider_calls| {
            TurnOutcome::from_answer(Some(&tools), answer.to_owned(), provider_calls)
        };
        assert_eq!(classify("done", 0).label(), "final_answer");
        assert_eq!(classify("done", 2).label(), "provider_side_tool_activity");
        assert_eq!(classify(CALL, 2).label(), "client_tool_calls");
        let unknown = classify("```tool_call\n{\"name\":\"rm\",\"arguments\":{}}\n```", 0);
        assert_eq!(unknown.label(), "malformed_output");
        assert!(unknown.calls().is_empty());
        assert_eq!(
            unknown.wire(true, 0).unwrap(),
            json!({"outcome": "malformed_output", "provider_tool_calls": 0, "reason": "unknown_tool"})
        );
    }

    #[test]
    fn without_offered_tools_a_call_block_is_only_text() {
        let outcome = TurnOutcome::from_answer(None, CALL.to_owned(), 0);
        assert_eq!(outcome, TurnOutcome::FinalAnswer(CALL.to_owned()));
        assert!(outcome.wire(false, 0).is_none());
        assert_eq!(outcome.wire(false, 1).unwrap()["provider_tool_calls"], 1);
    }

    #[test]
    fn client_calls_split_text_and_store_the_replayable_turn() {
        let outcome = TurnOutcome::from_answer(Some(&tools()), CALL.to_owned(), 0);
        assert_eq!(outcome.text(), "Checking.");
        assert_eq!(outcome.calls()[0].name, "bash");
        assert_eq!(outcome.calls()[0].arguments_json(), "{\"command\":\"ls\"}");
        assert!(outcome
            .stored_turn()
            .starts_with("Checking.\n\n```tool_call\n"));
    }

    #[test]
    fn refusal_ambiguity_capability_and_transport_failures_stay_distinct() {
        use GatewayErrorKind as Kind;
        for (kind, label) in [
            (Kind::ProviderRefused, "provider_refusal"),
            (Kind::DeliveryUnknown, "ambiguous_delivery"),
            (Kind::UnsupportedOutput, "unsupported_capability"),
            (Kind::ProviderInputRejected, "unsupported_capability"),
            (Kind::ProviderBusy, "provider_unavailable"),
            (Kind::Challenge, "provider_unavailable"),
            (Kind::SendNotReady, "provider_unavailable"),
            (Kind::ProviderBlocked, "provider_unavailable"),
            (Kind::Timeout, "transport_failure"),
            (Kind::BackendUnavailable, "transport_failure"),
            (Kind::Memory, "gateway_failure"),
        ] {
            let outcome = TurnOutcome::from_error(kind, false);
            assert_eq!(outcome.label(), label, "{kind:?}");
            assert!(outcome.text().is_empty() && outcome.calls().is_empty());
        }
        assert_eq!(
            TurnOutcome::from_error(Kind::Timeout, true),
            TurnOutcome::AmbiguousDelivery
        );
    }
}
