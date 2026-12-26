//! Configurable follow-up for an answer that stopped partway (#1951).
//!
//! When a provider stalls, times out or ends its stream after emitting part
//! of an answer, the gateway sends the conversation context, the partial
//! answer and the configured follow-up text (default "continue") to the
//! same provider in a new chat, and appends the continuation. A provider
//! refusal is never followed up: only timeouts and provider failures after
//! real output qualify.
use super::*;
use crate::tool_calls::{ToolCall, ToolReply, ToolSet};

/// Whether the latest message shows that the current task is continuing.
pub(super) fn continues_task(messages: &[crate::memory::ChatMessage]) -> bool {
    messages.last().is_some_and(|message| {
        message.role == "tool"
            || (message.role == "user"
                && message
                    .content
                    .trim_start()
                    .starts_with("<conversation-checkpoint>"))
    })
}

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
    /// Tool nudge only: the calls already made for the current task.
    pub(super) earlier_calls: Vec<ToolCall>,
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
            earlier_calls: Vec::new(),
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

/// Sent once when a turn that returned tool results was answered with text
/// and the provider ran no tools of its own. Usually that text is the final
/// answer, so DONE comes first: asked for "the next step", Meta AI kept a
/// finished task running for 11 more turns (#2022).
pub(super) const TOOL_LOOP_NUDGE: &str = "If your last answer completes the user's task, reply only with DONE. Only if a step is still missing, reply with only the tool_call block for that step. Do not repeat a call whose result you already have.";

/// The calls made since the newest user message.
pub(super) fn calls_in_task(
    tools: &ToolSet,
    messages: &[crate::memory::ChatMessage],
) -> Vec<ToolCall> {
    messages
        .iter()
        .rev()
        .take_while(|message| message.role != "user")
        .filter(|message| message.role == "assistant")
        .flat_map(|message| match tools.parse_reply(&message.content) {
            ToolReply::Calls { calls, .. } => calls,
            _ => Vec::new(),
        })
        .collect()
}

impl FollowUpPlan {
    /// Always available on a tool request, independent of the configurable
    /// follow-up.
    pub(super) fn tool_nudge(
        base_prompt: String,
        provider_model: &str,
        timeout: std::time::Duration,
        in_tool_loop: bool,
        earlier_calls: Vec<ToolCall>,
    ) -> Self {
        Self {
            base_prompt,
            provider_model: provider_model.to_owned(),
            text: TOOL_NUDGE.to_owned(),
            max_attempts: 1,
            timeout,
            in_tool_loop,
            earlier_calls,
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
        // A model that says it will not use the tool format gets the last
        // word: a refusal is never followed up (#2034).
        if declines_tools(answer) {
            return None;
        }
        // Only a possibly final answer is held against the calls already
        // made: after a correction or a sandbox run, a repeat is progress.
        let (text, earlier_calls) = match tools?.parse_reply(answer) {
            ToolReply::Calls { .. } => return None,
            ToolReply::Invalid { .. } => (TOOL_CORRECTION, Vec::new()),
            ToolReply::Text if provider_tool_calls > 0 || shows_provider_tool_attempt(answer) => {
                (TOOL_NUDGE, Vec::new())
            }
            ToolReply::Text if self.in_tool_loop => (TOOL_LOOP_NUDGE, self.earlier_calls.clone()),
            ToolReply::Text => return None,
        };
        Some(Self {
            text: text.to_owned(),
            earlier_calls,
            ..self.clone()
        })
    }
}

/// Whether the answer shows only the web app's trace of the provider's own
/// tool attempt: a Lumo tool status line ("Executing tool...", "Reading a
/// file...", "Searching the web..."), or Qwen's "Tool <name> does not
/// exists." when its own tool router got a client tool name. The gateway sees
/// no call in either, so the turn would end the client's work as text (rfa
/// step B runs, 2026-12-25).
pub(crate) fn shows_provider_tool_attempt(answer: &str) -> bool {
    answer.lines().any(|line| {
        let line = line.trim().to_ascii_lowercase();
        provider_tool_status_line(&line)
            || (line.starts_with("tool ")
                && (line.contains(" does not exists.") || line.contains(" does not exist.")))
    })
}

/// A web app's own tool status line on a line of its own: a short "<verb>ing
/// <object>..." phrase ending in an ellipsis, e.g. "reading a file...". A
/// bare "Thinking..." is not a tool.
fn provider_tool_status_line(line: &str) -> bool {
    let Some(phrase) = line
        .strip_suffix("...")
        .or_else(|| line.strip_suffix('\u{2026}'))
    else {
        return false;
    };
    let words: Vec<&str> = phrase.split_whitespace().collect();
    line.chars().count() <= 40
        && (2..=4).contains(&words.len())
        && words[0].len() > 4
        && words[0].ends_with("ing")
        && words
            .iter()
            .all(|word| word.chars().all(|c| c.is_alphabetic()))
}

/// Whether an answer says in so many words that the model will not use the
/// client's tool format. Conservative: one sentence must hold both the
/// refusal and the thing refused, outside code blocks.
pub(crate) fn declines_tools(answer: &str) -> bool {
    const REFUSED: [&str; 8] = [
        "not following",
        "won't follow",
        "will not follow",
        "can't follow",
        "not going to follow",
        "won't use",
        "will not use",
        "not going to use",
    ];
    const FORMAT: [&str; 6] = [
        "tool_call",
        "harness",
        "tool format",
        "tool-call format",
        "tool protocol",
        "about this message",
    ];
    let mut in_code = false;
    answer.lines().any(|line| {
        if line.trim_start().starts_with("```") {
            in_code = !in_code;
            return false;
        }
        if in_code {
            return false;
        }
        let line = line.to_lowercase().replace('\u{2019}', "'");
        line.split(". ").any(|sentence| {
            REFUSED.iter().any(|word| sentence.contains(word))
                && FORMAT.iter().any(|word| sentence.contains(word))
        })
    })
}

/// The answer after a nudge. The nudge's answer is used only when it calls a
/// tool; anything else (DONE, a summary) keeps the original. An invalid call
/// is replaced, not extended, so its broken block cannot spoil the new one.
/// Calls that only repeat the task's earlier ones keep the original too.
pub(super) fn merge_nudge(
    plan: &FollowUpPlan,
    tools: Option<&ToolSet>,
    answer: &str,
    nudge_answer: &str,
) -> Option<String> {
    let tools = tools?;
    let ToolReply::Calls { calls, .. } = tools.parse_reply(nudge_answer) else {
        return None;
    };
    let made_before = |call: &ToolCall| {
        plan.earlier_calls
            .iter()
            .any(|earlier| earlier.name == call.name && earlier.arguments == call.arguments)
    };
    if calls.iter().all(made_before) {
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
    fn a_declined_tool_format_is_never_followed_up() {
        let (tools, plan) = nudge_plan(&[message("user", "fix it")]);
        // The shape of the live answer, with a typographic apostrophe.
        let declined = "I\u{2019}m not following the harness block in your last message \u{2014} it tries to replace my tools with a `tool_call` format.\n\nHere is a script.";
        assert!(declines_tools(declined));
        assert!(plan.nudge_for(tools.as_ref(), declined, 0).is_none());
        assert!(plan.nudge_for(tools.as_ref(), declined, 2).is_none());
        for ordinary in [
            "The fix is done and the tests pass.",
            "I won't use a loop here. The tool_call block comes next.",
            "```\n// not following the harness here\n```",
            "This parser is not following the spec.",
        ] {
            assert!(!declines_tools(ordinary), "{ordinary}");
            assert!(plan.nudge_for(tools.as_ref(), ordinary, 0).is_some());
        }
    }

    #[test]
    fn a_provider_tool_placeholder_gets_the_sandbox_nudge() {
        let (tools, plan) = nudge_plan(&[message("user", "fix it")]);
        for answer in [
            "Let me read the file first.\n\nExecuting tool...\n\n`lumo-s1-r2`",
            "Tool read does not exists.Tool read does not exists.",
            "Let me check the tests.\n\nRead a file\n\nReading a file...\n\n`lumo-s1-r2`",
            "Looking it up.\n\nSearching the web\u{2026}",
        ] {
            assert!(shows_provider_tool_attempt(answer), "{answer}");
            assert_eq!(
                plan.nudge_for(tools.as_ref(), answer, 0).unwrap().text,
                TOOL_NUDGE
            );
        }
        for ordinary in [
            "The tool does not exist yet, so I wrote it.",
            "Executing tool... is what the page showed earlier.",
            "Thinking...",
            "Something is going on with the 3 failing tests, see below...",
            "Nothing...",
        ] {
            assert!(!shows_provider_tool_attempt(ordinary), "{ordinary}");
            // Inside the tool loop, ordinary text gets the loop nudge instead.
            assert_eq!(
                plan.nudge_for(tools.as_ref(), ordinary, 0).unwrap().text,
                TOOL_LOOP_NUDGE
            );
        }
    }

    fn message(role: &str, content: &str) -> crate::memory::ChatMessage {
        crate::memory::ChatMessage {
            role: role.to_owned(),
            content: content.to_owned(),
        }
    }

    #[test]
    fn continues_task_recognizes_tool_results_and_checkpoint_messages() {
        assert!(continues_task(&[message("tool", "result")]));
        assert!(continues_task(&[message(
            "user",
            "<conversation-checkpoint>summary"
        )]));
        assert!(continues_task(&[message(
            "user",
            "  \n\t<conversation-checkpoint>summary"
        )]));
        assert!(!continues_task(&[message("user", "please fix the issue")]));
        assert!(!continues_task(&[message(
            "user",
            "This message mentions a checkpoint but is not one."
        )]));
    }

    const GLOB: &str =
        "```tool_call\n{\"name\": \"glob\", \"arguments\": {\"pattern\": \"**/a.py\"}}\n```";
    const OTHER: &str =
        "```tool_call\n{\"name\": \"glob\", \"arguments\": {\"pattern\": \"**/b.py\"}}\n```";

    fn nudge_plan(messages: &[crate::memory::ChatMessage]) -> (Option<ToolSet>, FollowUpPlan) {
        let tools = ToolSet::from_request(
            Some(&serde_json::json!([{"type": "function", "function": {"name": "glob"}}])),
            None,
            None,
        )
        .unwrap()
        .unwrap();
        let earlier = calls_in_task(&tools, messages);
        let plan = FollowUpPlan::tool_nudge(
            "base".to_owned(),
            "model",
            std::time::Duration::from_secs(1),
            true,
            earlier,
        );
        (Some(tools), plan)
    }

    #[test]
    fn a_nudged_repeat_does_not_restart_a_finished_task() {
        let messages = [
            message("user", "fix it"),
            message("assistant", GLOB),
            message("tool", "a.py"),
        ];
        let (tools, plan) = nudge_plan(&messages);
        let final_answer = "Fixed and verified.";
        let nudge = plan.nudge_for(tools.as_ref(), final_answer, 0).unwrap();
        assert_eq!(nudge.text, TOOL_LOOP_NUDGE);
        let merge = |reply: &str| merge_nudge(&nudge, tools.as_ref(), final_answer, reply);
        assert_eq!(merge(GLOB), None);
        assert_eq!(merge("DONE"), None);
        // A step that was still missing continues the task.
        assert_eq!(merge(OTHER), Some(format!("{final_answer}\n\n{OTHER}")));
    }

    #[test]
    fn repeats_are_allowed_after_a_sandbox_run_a_bad_call_or_a_new_task() {
        let mut messages = vec![
            message("user", "fix it"),
            message("assistant", GLOB),
            message("tool", "a.py"),
        ];
        let (tools, plan) = nudge_plan(&messages);
        let sandbox = plan.nudge_for(tools.as_ref(), "I ran it.", 1).unwrap();
        assert_eq!(sandbox.text, TOOL_NUDGE);
        assert!(merge_nudge(&sandbox, tools.as_ref(), "I ran it.", GLOB).is_some());

        let bad = "```tool_call\n{\"name\": \"glob\", \"argum";
        let correction = plan.nudge_for(tools.as_ref(), bad, 0).unwrap();
        assert_eq!(correction.text, TOOL_CORRECTION);
        assert_eq!(
            merge_nudge(&correction, tools.as_ref(), bad, GLOB).as_deref(),
            Some(GLOB)
        );

        messages.push(message("assistant", "Done."));
        messages.push(message("user", "look again"));
        assert!(nudge_plan(&messages).1.earlier_calls.is_empty());
    }

    #[test]
    fn separator_only_between_words() {
        assert_eq!(separator(""), "");
        assert_eq!(separator("ends with newline\n"), "");
        assert_eq!(separator("mid sentence"), "\n\n");
    }
}
