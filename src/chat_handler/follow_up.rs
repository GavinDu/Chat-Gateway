//! Configurable follow-up for an answer that stopped partway (#1951).
//!
//! When a provider stalls, times out or ends its stream after emitting part
//! of an answer, the gateway sends the conversation context, the partial
//! answer and the configured follow-up text (default "continue") to the
//! same provider in a new chat, and appends the continuation. A provider
//! refusal is never followed up: only timeouts and provider failures after
//! real output qualify.
use super::*;
use crate::tool_calls::{ToolReply, ToolSet};

/// Everything a follow-up send needs, captured at dispatch.
#[derive(Clone)]
pub(super) struct FollowUpPlan {
    /// The full context that was sent for this turn (the replay prompt when
    /// the turn itself continued a provider thread).
    pub(super) base_prompt: String,
    pub(super) provider_model: String,
    pub(super) text: String,
    pub(super) max_attempts: u32,
    pub(super) timeout: std::time::Duration,
    /// Tool nudge only: the conversation already holds tool results.
    pub(super) in_tool_loop: bool,
}

impl FollowUpPlan {
    pub(super) fn for_attempt(
        state: &AppState,
        provider: &str,
        base_prompt: String,
        provider_model: &str,
        timeout: std::time::Duration,
    ) -> Option<Self> {
        let config = &state.cfg.server.follow_up;
        config.applies_to(provider).then(|| Self {
            base_prompt,
            provider_model: provider_model.to_owned(),
            text: config.prompt.clone(),
            max_attempts: config.max_attempts,
            timeout,
            in_tool_loop: false,
        })
    }

    /// Whether an answer that failed with `error` after `partial` output
    /// gets follow-up number `sent + 1`.
    pub(super) fn applies(
        &self,
        error: &chat_backend::GatewayError,
        partial: &str,
        sent: u32,
    ) -> bool {
        sent < self.max_attempts && !partial.trim().is_empty() && eligible(error.kind)
    }
}

/// Sent once when a tool request was answered with text while the provider
/// ran its own tools (#1984): those cannot reach the client's machine.
pub(super) const TOOL_NUDGE: &str = "Your own tools and sandbox cannot reach the user's machine, so nothing you ran there happened for the user. Reply now with only the tool_call block for your next step. If the user's task is already complete, reply only with DONE.";

impl FollowUpPlan {
    /// Always available on a tool request, independent of the configurable
    /// follow-up.
    pub(super) fn tool_nudge(
        base_prompt: String,
        provider_model: &str,
        timeout: std::time::Duration,
        in_tool_loop: bool,
    ) -> Self {
        Self {
            base_prompt,
            provider_model: provider_model.to_owned(),
            text: TOOL_NUDGE.to_owned(),
            max_attempts: 1,
            timeout,
            in_tool_loop,
        }
    }
}

/// Sent once when the answer held a `tool_call` block that is not a valid
/// call of an offered tool.
pub(super) const TOOL_CORRECTION: &str = "The tool_call block in your last answer was not a valid call of a listed tool, so nothing ran. Reply now with only one valid tool_call block for your next step, using a tool name and parameters from the list.";

impl FollowUpPlan {
    /// The one corrective follow-up a finished tool-request answer needs, if
    /// any: an invalid call; text while the provider ran its own tools; or
    /// text inside a tool loop (a text plan there ends the client's loop).
    pub(super) fn nudge_for(
        &self,
        tools: Option<&ToolSet>,
        answer: &str,
        provider_tool_calls: u32,
    ) -> Option<Self> {
        let text = match tools?.parse_reply(answer) {
            ToolReply::Calls { .. } => return None,
            ToolReply::Invalid { .. } => TOOL_CORRECTION,
            ToolReply::Text if provider_tool_calls > 0 || self.in_tool_loop => TOOL_NUDGE,
            ToolReply::Text => return None,
        };
        Some(Self {
            text: text.to_owned(),
            ..self.clone()
        })
    }
}

/// The answer after a nudge. The nudge's answer is used only when it calls a
/// tool; anything else (DONE, a summary) keeps the original. An invalid call
/// is replaced, not extended, so its broken block cannot spoil the new one.
pub(super) fn merge_nudge(
    tools: Option<&ToolSet>,
    answer: &str,
    nudge_answer: &str,
) -> Option<String> {
    let tools = tools?;
    if !matches!(tools.parse_reply(nudge_answer), ToolReply::Calls { .. }) {
        return None;
    }
    Some(match tools.parse_reply(answer) {
        ToolReply::Invalid { .. } => nudge_answer.to_owned(),
        _ => format!("{answer}{}{nudge_answer}", separator(answer)),
    })
}

/// Content-free audit and log record of a tool nudge.
pub(super) fn record_tool_nudge(
    state: &AppState,
    request_id: &str,
    provider: &str,
    provider_tool_calls: u32,
) {
    state.audit.span(
        request_id,
        "tool_nudge",
        Some(provider),
        None,
        serde_json::json!({ "provider_tool_calls": provider_tool_calls }),
    );
    tracing::info!(
        request_id = %request_id,
        provider = %provider,
        provider_tool_calls,
        "provider used its own tools instead of the client's; sending the tool nudge"
    );
}

/// Only an answer that broke off qualifies. Refusals, rejected input,
/// expired sessions, challenges and unconfirmed sends never do.
pub(super) fn eligible(kind: chat_backend::GatewayErrorKind) -> bool {
    matches!(
        kind,
        chat_backend::GatewayErrorKind::Timeout | chat_backend::GatewayErrorKind::ProviderFailure
    )
}

/// Text placed between the partial answer and its continuation.
pub(super) fn separator(partial: &str) -> &'static str {
    if partial.is_empty() || partial.ends_with(char::is_whitespace) {
        ""
    } else {
        "\n\n"
    }
}

/// Send one follow-up to `provider` while the caller still holds its permit.
pub(super) async fn send(
    state: &AppState,
    provider: &str,
    plan: &FollowUpPlan,
    partial: &str,
    correlation: Option<chat_backend::AttemptCorrelation>,
) -> std::result::Result<
    tokio::sync::mpsc::Receiver<Result<chat_backend::ChatEvent, chat_backend::GatewayError>>,
    chat_backend::GatewayError,
> {
    let provider_id = ProviderId::new(provider.to_owned()).ok_or_else(|| {
        chat_backend::GatewayError::provider_failure("invalid follow-up provider identifier")
    })?;
    state
        .chat_service
        .observed_stream_with_timeout(
            BackendRequest {
                provider: provider_id,
                prompt: crate::context::render_follow_up_prompt(
                    &plan.base_prompt,
                    partial,
                    &plan.text,
                ),
                model: plan.provider_model.clone(),
                has_history: false,
                thread_url: None,
            },
            plan.timeout,
            correlation,
        )
        .await
        .map(|stream| stream.events)
}

/// Content-free audit and log record of one follow-up.
pub(super) fn record(
    state: &AppState,
    request_id: &str,
    provider: &str,
    attempt: u32,
    error: &chat_backend::GatewayError,
    partial: &str,
) {
    let reason = safe_backend_reason(Some(error.kind));
    state.audit.span(
        request_id,
        "follow_up",
        Some(provider),
        None,
        serde_json::json!({
            "attempt": attempt,
            "reason": reason,
            "partial_chars": partial.chars().count(),
        }),
    );
    tracing::info!(
        request_id = %request_id,
        provider = %provider,
        attempt,
        reason,
        "answer stopped partway; sending configured follow-up"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use chat_backend::GatewayErrorKind;

    #[test]
    fn only_interrupted_answers_qualify() {
        assert!(eligible(GatewayErrorKind::Timeout));
        assert!(eligible(GatewayErrorKind::ProviderFailure));
        for kind in [
            GatewayErrorKind::ProviderRefused,
            GatewayErrorKind::ProviderInputRejected,
            GatewayErrorKind::SessionExpired,
            GatewayErrorKind::Challenge,
            GatewayErrorKind::DeliveryUnknown,
            GatewayErrorKind::ProviderBusy,
        ] {
            assert!(!eligible(kind), "{kind:?}");
        }
    }

    #[test]
    fn separator_only_between_words() {
        assert_eq!(separator(""), "");
        assert_eq!(separator("ends with newline\n"), "");
        assert_eq!(separator("mid sentence"), "\n\n");
    }
}
