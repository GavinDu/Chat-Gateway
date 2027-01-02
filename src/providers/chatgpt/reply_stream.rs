//! ChatGPT's own reply stream, decoded from the page's conversation responses.
//!
//! ChatGPT renders some answers through its DIL rich-markup runner. When that
//! runner fails inside the embedded browser the page shows only "This response
//! couldn't load" although the answer was delivered (#1933). The answer is in
//! the `POST /backend-api/f/conversation` (and `/resume`) event stream, which
//! the page observer receives as a buffered body once each response finishes.
//! This decoder replays that stream's delta encoding and returns the final
//! assistant answer as Markdown. Nothing here logs content.

use serde_json::Value;

/// Bound the retained stream so a runaway response cannot grow memory.
const MAX_RETAINED_BODY_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Default)]
struct Message {
    id: String,
    final_answer: bool,
    text: String,
    /// Messages whose text this one already contains. After its own tool
    /// use, ChatGPT streams the parts and the combined answer side by side.
    sources: Vec<String>,
}

/// Accumulates every conversation response body seen during one attempt.
#[derive(Debug, Default)]
pub(crate) struct ReplyStream {
    /// The provider's own error code for this turn, as a bounded content-free label; the error text is never kept.
    error_code: Option<String>,
    /// The stream carried a frame with a non-empty `error` field (#2081).
    /// Only the fact is kept; the provider's notice text never is.
    error_seen: bool,
    messages: Vec<Message>,
    current: Option<usize>,
    /// The stream's message number (`c`) to the message it updates.
    cursors: std::collections::HashMap<u64, usize>,
    last_op: Option<(String, String)>,
    done: bool,
    started: usize,
    finished: usize,
    retained_bytes: usize,
    /// ChatGPT's own tool calls in this attempt (#1984, #1872): message ids
    /// already counted, and calls per sanitized recipient name.
    tool_message_ids: std::collections::HashSet<String>,
    provider_tools: std::collections::BTreeMap<String, u32>,
    /// Qwen's answer-phase text for this attempt (#2144). Qwen streams a
    /// thinking summary and then the answer as incremental deltas.
    qwen_answer: Option<String>,
    /// Qwen's completion endpoint answered with Alibaba's bot-validation
    /// block (`FAIL_SYS_USER_VALIDATE` / `RGV587_ERROR`, #2217): the WAF
    /// rejected the prompt and the page opens its captcha.
    qwen_validation_blocked: bool,
    /// Qwen answered with its usage-limit notice (`update_member` with a
    /// `recovery_time`, #2217) instead of a reply.
    qwen_usage_limited: bool,
    conversation_id: Option<String>,
    rate_limited: bool,
}

fn sanitized_conversation_id(id: &str) -> Option<String> {
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        None
    } else {
        Some(id.to_owned())
    }
}

/// A provider tool name as a bounded, content-free label.
fn tool_label(recipient: &str) -> String {
    let ok = !recipient.is_empty()
        && recipient.len() <= 64
        && recipient
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
    if ok {
        recipient.to_ascii_lowercase()
    } else {
        "other".to_owned()
    }
}

/// The conversation endpoints whose bodies carry the reply. `prepare` and
/// other `/f/conversation/*` calls carry none.
pub(crate) fn is_reply_stream_request(method: &str, url: &url::Url) -> bool {
    method.eq_ignore_ascii_case("POST")
        && url.host_str() == Some("chatgpt.com")
        && matches!(
            url.path(),
            "/backend-api/f/conversation" | "/backend-api/f/conversation/resume"
        )
}

/// Qwen's completion stream (`POST /api/v2/chat/completions?chat_id=...`).
pub(crate) fn is_qwen_reply_stream_request(method: &str, url: &url::Url) -> bool {
    method.eq_ignore_ascii_case("POST")
        && url.host_str() == Some("chat.qwen.ai")
        && url.path() == "/api/v2/chat/completions"
}

/// Alibaba's bot-validation reply: a JSON body whose `ret` codes include
/// `FAIL_SYS_USER_VALIDATE` or an `RGV587_ERROR` (the captcha "punish" flow).
fn qwen_validation_block(body: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(body.trim()) else {
        return false;
    };
    value
        .get("ret")
        .and_then(Value::as_array)
        .is_some_and(|codes| {
            codes.iter().filter_map(Value::as_str).any(|code| {
                code.starts_with("FAIL_SYS_USER_VALIDATE") || code.starts_with("RGV587_ERROR")
            })
        })
}

/// Qwen's usage-limit notice: an answer delta whose `extra` asks the user to
/// upgrade (`update_member: true`) and names a `recovery_time`.
fn qwen_usage_limit_notice(delta: &Value) -> bool {
    let Some(extra) = delta.get("extra") else {
        return false;
    };
    extra.get("update_member").and_then(Value::as_bool) == Some(true)
        && extra.get("recovery_time").is_some_and(Value::is_number)
}

impl ReplyStream {
    /// Feed one finished Qwen completion body (#2144): keep only the
    /// `answer` phase (never the thinking summary) and end on its
    /// `finished` status. Nothing here logs content.
    pub(crate) fn qwen_response_finished(&mut self, body: &[u8]) {
        self.finished = self.finished.saturating_add(1);
        self.retained_bytes = self.retained_bytes.saturating_add(body.len());
        if self.retained_bytes > MAX_RETAINED_BODY_BYTES {
            return;
        }
        let text = String::from_utf8_lossy(body);
        if qwen_validation_block(&text) {
            self.qwen_validation_blocked = true;
            return;
        }
        for line in text.lines() {
            let Some(data) = line.strip_prefix("data:") else {
                continue;
            };
            let Ok(event) = serde_json::from_str::<Value>(data.trim()) else {
                continue;
            };
            let Some(delta) = event.pointer("/choices/0/delta") else {
                continue;
            };
            if delta.get("phase").and_then(Value::as_str) != Some("answer") {
                continue;
            }
            if qwen_usage_limit_notice(delta) {
                // The notice is not a reply: never deliver it as one.
                self.qwen_usage_limited = true;
                self.qwen_answer = None;
                return;
            }
            let answer = self.qwen_answer.get_or_insert_with(String::new);
            if let Some(content) = delta.get("content").and_then(Value::as_str) {
                answer.push_str(content);
            }
            if delta.get("status").and_then(Value::as_str) == Some("finished") {
                self.done = true;
            }
        }
    }

    /// Whether this attempt's completion was rejected by the provider's bot
    /// validation (#2217). Only a flag; no content is kept.
    pub(crate) fn validation_blocked(&self) -> bool {
        self.qwen_validation_blocked
    }

    /// Whether this attempt's completion was Qwen's usage-limit notice.
    pub(crate) fn usage_limited(&self) -> bool {
        self.qwen_usage_limited
    }

    pub(crate) fn request_started(&mut self) {
        self.started = self.started.saturating_add(1);
    }

    pub(crate) fn note_http_status(&mut self, status: u16) {
        if status == 429 {
            self.rate_limited = true;
        }
    }

    pub(crate) fn conversation_id(&self) -> Option<&str> {
        self.conversation_id.as_deref()
    }

    pub(crate) fn rate_limited(&self) -> bool {
        self.rate_limited
    }

    pub(crate) fn stream_started(&self) -> bool {
        self.started > 0
    }

    /// Feed one finished response body (the stream or a resume of it).
    pub(crate) fn response_finished(&mut self, body: &[u8]) {
        self.finished = self.finished.saturating_add(1);
        self.retained_bytes = self.retained_bytes.saturating_add(body.len());
        if self.retained_bytes > MAX_RETAINED_BODY_BYTES {
            return;
        }
        let text = String::from_utf8_lossy(body);
        for line in text.lines() {
            let Some(data) = line.strip_prefix("data:") else {
                continue;
            };
            let data = data.trim();
            if data == "[DONE]" {
                self.done = true;
                continue;
            }
            if let Ok(event) = serde_json::from_str::<Value>(data) {
                self.apply_event(&event);
            }
        }
    }

    /// A conversation request is still streaming (its body has not arrived).
    pub(crate) fn pending(&self) -> bool {
        self.started > self.finished
    }

    pub(crate) fn done(&self) -> bool {
        self.done
    }

    /// Returns the sanitized provider error code for this turn, if present.
    pub(crate) fn error_code(&self) -> Option<&str> {
        self.error_code.as_deref()
    }

    /// The provider ended this turn with an error frame and no answer, for
    /// example a temporary account block ("try again later", #2081). Nothing
    /// more will come for this turn.
    pub(crate) fn blocked(&self) -> bool {
        self.error_seen && self.final_reply().is_none()
    }

    /// Calls ChatGPT made to its own tools (code execution, connectors,
    /// browsing) during this attempt, by tool name. The gateway never sees
    /// or controls these; they are reported, never delivered.
    pub(crate) fn provider_tool_calls(&self) -> Vec<(String, u32)> {
        self.provider_tools
            .iter()
            .map(|(name, count)| (name.clone(), *count))
            .collect()
    }

    fn note_tool_call(&mut self, id: &str, recipient: &str) {
        if recipient == "all" || !self.tool_message_ids.insert(id.to_owned()) {
            return;
        }
        *self
            .provider_tools
            .entry(tool_label(recipient))
            .or_default() += 1;
    }

    /// The final assistant answer (all final-channel fragments in order) once
    /// the stream has ended, converted from DIL markup to Markdown.
    pub(crate) fn final_reply(&self) -> Option<(String, String)> {
        if !self.done {
            return None;
        }
        if let Some(answer) = &self.qwen_answer {
            return (!answer.trim().is_empty()).then(|| ("qwen".to_owned(), answer.clone()));
        }
        let is_part = |id: &String| {
            self.messages.iter().any(|message| {
                message.final_answer && message.id != *id && message.sources.contains(id)
            })
        };
        let mut finals = self
            .messages
            .iter()
            .filter(|message| message.final_answer && !is_part(&message.id));
        let first = finals.next()?;
        let mut text = first.text.clone();
        for message in finals {
            text.push_str(&message.text);
        }
        let text = dil_markup_to_markdown(&text);
        (!text.trim().is_empty()).then(|| (first.id.clone(), text))
    }

    fn apply_event(&mut self, event: &Value) {
        let Some(object) = event.as_object() else {
            return;
        };
        if self.error_code.is_none() {
            if let Some(code) = object.get("error_code").and_then(Value::as_str) {
                self.error_code = Some(tool_label(code));
            }
        }
        if self.conversation_id.is_none() {
            if let Some(id) = object
                .get("conversation_id")
                .and_then(Value::as_str)
                .and_then(sanitized_conversation_id)
            {
                self.conversation_id = Some(id);
            }
        }
        if object
            .get("error")
            .and_then(Value::as_str)
            .is_some_and(|text| !text.trim().is_empty())
        {
            self.error_seen = true;
        }
        if object.get("type").and_then(Value::as_str) == Some("message_stream_complete") {
            self.done = true;
            return;
        }
        // Updates of several messages can interleave; `c` names the one this
        // event belongs to. Without it, the event continues the current one.
        let cursor = object.get("c").and_then(Value::as_u64);
        let path = object.get("p").and_then(Value::as_str);
        let op = object.get("o").and_then(Value::as_str);
        let Some(value) = object.get("v") else {
            return;
        };
        if let Some(message) = value
            .get("message")
            .filter(|_| matches!(path, None | Some("")))
        {
            self.add_message(message);
            if let (Some(cursor), Some(index)) = (cursor, self.current) {
                self.cursors.insert(cursor, index);
            }
            return;
        }
        if let Some(cursor) = cursor {
            if let Some(index) = self.cursors.get(&cursor) {
                self.current = Some(*index);
            }
        }
        match (path, op, value) {
            // A patch is a list of operations; with no path/op it is implied.
            (None | Some(""), None | Some("patch"), Value::Array(operations)) => {
                for operation in operations {
                    let (Some(path), Some(op)) = (
                        operation.get("p").and_then(Value::as_str),
                        operation.get("o").and_then(Value::as_str),
                    ) else {
                        continue;
                    };
                    if let Some(value) = operation.get("v") {
                        self.apply_operation(path, op, value);
                        self.last_op = Some((path.to_owned(), op.to_owned()));
                    }
                }
            }
            (Some(path), Some(op), value) if !path.is_empty() => {
                self.apply_operation(path, op, value);
                self.last_op = Some((path.to_owned(), op.to_owned()));
            }
            // A bare value continues the previous path and operation.
            (None, None, Value::String(_)) => {
                if let Some((path, op)) = self.last_op.clone() {
                    self.apply_operation(&path, &op, value);
                }
            }
            _ => {}
        }
    }

    fn add_message(&mut self, message: &Value) {
        let Some(id) = message.get("id").and_then(Value::as_str) else {
            return;
        };
        let role = message.pointer("/author/role").and_then(Value::as_str);
        let recipient = message.get("recipient").and_then(Value::as_str);
        let channel = message.get("channel").and_then(Value::as_str);
        let content_type = message
            .pointer("/content/content_type")
            .and_then(Value::as_str);
        let text = message
            .pointer("/content/parts/0")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if let (Some("assistant"), Some(recipient)) = (role, recipient) {
            self.note_tool_call(id, recipient);
        }
        let final_answer = role == Some("assistant")
            && recipient.is_none_or(|recipient| recipient == "all")
            && matches!(channel, None | Some("final"))
            && content_type == Some("text");
        let sources = message
            .pointer("/metadata/source_message_ids")
            .map(string_list)
            .unwrap_or_default();
        if let Some(index) = self.messages.iter().position(|known| known.id == id) {
            self.messages[index].final_answer = final_answer;
            self.messages[index].text = text;
            self.messages[index].sources = sources;
            self.current = Some(index);
        } else {
            self.messages.push(Message {
                id: id.to_owned(),
                final_answer,
                text,
                sources,
            });
            self.current = Some(self.messages.len() - 1);
        }
        self.last_op = None;
    }

    fn apply_operation(&mut self, path: &str, op: &str, value: &Value) {
        if let ("/message/recipient", "replace", Value::String(recipient)) = (path, op, value) {
            if let Some(id) = self
                .current
                .and_then(|index| self.messages.get(index))
                .map(|message| message.id.clone())
            {
                self.note_tool_call(&id, recipient);
            }
        }
        let Some(message) = self.current.and_then(|index| self.messages.get_mut(index)) else {
            return;
        };
        match (path, op, value) {
            ("/message/content/parts/0", "append", Value::String(text)) => {
                message.text.push_str(text);
            }
            ("/message/content/parts/0", "replace", Value::String(text)) => {
                message.text.clone_from(text);
            }
            ("/message/metadata/source_message_ids", "append", ids) => {
                message.sources.extend(string_list(ids));
            }
            ("/message/metadata/source_message_ids", _, ids) => {
                message.sources = string_list(ids);
            }
            ("/message/metadata", "append", Value::Object(metadata)) => {
                if let Some(ids) = metadata.get("source_message_ids") {
                    message.sources.extend(string_list(ids));
                }
            }
            // Commentary and tool-addressed messages are never the answer.
            ("/message/channel", "replace", Value::String(channel)) => {
                message.final_answer &= channel == "final";
            }
            ("/message/recipient", "replace", Value::String(recipient)) => {
                message.final_answer &= recipient == "all";
            }
            _ => {}
        }
    }
}

fn string_list(value: &Value) -> Vec<String> {
    let strings = value.as_array().into_iter().flatten();
    strings
        .filter_map(|item| item.as_str().map(str::to_owned))
        .collect()
}

/// ChatGPT's layout elements as seen in live answers. Only these are removed:
/// other tag-like text (`Option<str>`, `<div>`) belongs to the answer.
const DIL_ELEMENTS: &str = "box|text|row|column|col|stack|grid|card|badge|icon|caption|escape";

/// Some answers wrap Markdown in ChatGPT's layout tags (`<box ...>`,
/// `<badge ...>`) and indent the wrapped content. Drop those tags and that
/// indentation, outside code; other answers pass through unchanged. The
/// content of `<escape>` is verbatim and keeps its indentation.
fn dil_markup_to_markdown(text: &str) -> String {
    let tag = dil_tag();
    let mut found = false;
    let mut output = String::with_capacity(text.len());
    // The indentation of each open layout element's content, known from its
    // first line, and the indentation of an open code fence.
    let mut layers: Vec<Option<usize>> = Vec::new();
    let mut fence_indent: Option<usize> = None;
    let mut last_blank = false;
    for line in text.lines() {
        let indent = line.len() - line.trim_start_matches(' ').len();
        if let Some(fence) = fence_indent {
            let line = &line[fence.min(indent)..];
            if line.trim_start().starts_with("```") {
                fence_indent = None;
                // `</escape>` can follow the closing fence directly.
                output.push_str(&tag.replace_all(line, ""));
            } else {
                output.push_str(line);
            }
            output.push('\n');
            last_blank = false;
            continue;
        }
        let blank_line = line.trim().is_empty();
        let dedent = match layers.last_mut() {
            Some(layer) if !blank_line => indent.min(*layer.get_or_insert(indent)),
            _ => 0,
        };
        if line.trim_start().starts_with("```") {
            fence_indent = Some(dedent);
            output.push_str(&line[dedent..]);
            output.push('\n');
            last_blank = false;
            continue;
        }
        let mut stripped = String::with_capacity(line.len());
        let mut line_has_tag = false;
        // Text between backticks (odd pieces) is code.
        for (piece, content) in line.split('`').enumerate() {
            if piece > 0 {
                stripped.push('`');
            }
            if piece % 2 == 1 {
                stripped.push_str(content);
                continue;
            }
            for element in tag.find_iter(content) {
                line_has_tag = true;
                let element = element.as_str();
                if element.contains("escape") {
                    continue;
                }
                if element.starts_with("</") {
                    layers.pop();
                } else if !element.ends_with("/>") {
                    layers.push(None);
                }
            }
            stripped.push_str(&tag.replace_all(content, ""));
        }
        found |= line_has_tag;
        let kept = if line_has_tag {
            stripped.trim()
        } else {
            &stripped[dedent..]
        };
        // `<escape>` can also open right before a fence.
        if line_has_tag && kept.starts_with("```") {
            fence_indent = Some(0);
        }
        // A line that held only a tag must not add blank lines.
        let blank = kept.trim().is_empty();
        if !(blank && last_blank) {
            output.push_str(kept);
            output.push('\n');
        }
        last_blank = blank;
    }
    if !found {
        return text.to_owned();
    }
    output.trim().to_owned()
}

fn dil_tag() -> regex::Regex {
    regex::Regex::new(&format!(
        r"</?(?:{DIL_ELEMENTS})(?:\s+[a-zA-Z_:][-a-zA-Z0-9_:.]*(?:=(?:\{{[^}}]*\}}|\x22[^\x22]*\x22|'[^']*'|[^\s>]+))?)*\s*/?>"
    ))
    .expect("static DIL tag regex")
}

#[cfg(test)]
mod qwen_reply_stream_tests {
    use super::*;

    const STREAM: &str = concat!(
        "data: {\"response.created\":{\"chat_id\":\"c\",\"response_id\":\"r\"}}\n\n",
        "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"\",\"phase\":\"thinking_summary\",\"status\":\"typing\",\"extra\":{\"summary_thought\":{\"content\":[\"private thought\"]}}}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"\",\"phase\":\"thinking_summary\",\"status\":\"finished\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"Hello, \",\"phase\":\"answer\",\"status\":\"typing\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"**world**\",\"phase\":\"answer\",\"status\":\"typing\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"\",\"phase\":\"answer\",\"status\":\"finished\"}}]}\n\n",
    );

    fn url(value: &str) -> url::Url {
        url::Url::parse(value).unwrap()
    }

    #[test]
    fn a_bot_validation_reply_is_flagged_and_never_an_answer() {
        let mut stream = ReplyStream::default();
        stream.qwen_response_finished(
            br#"{"ret":["FAIL_SYS_USER_VALIDATE","RGV587_ERROR::SM::busy"],"data":{"url":"https://chat.qwen.ai//api/v2/chat/completions/_____tmd_____/punish?x5secdata=x"}}"#,
        );
        assert!(stream.validation_blocked());
        assert!(stream.final_reply().is_none());
        let mut normal = ReplyStream::default();
        normal.qwen_response_finished(
            b"data: {\"choices\":[{\"delta\":{\"phase\":\"answer\",\"content\":\"ret FAIL_SYS_USER_VALIDATE\",\"status\":\"finished\"}}]}\n",
        );
        assert!(
            !normal.validation_blocked(),
            "answer text mentioning the code is not a block"
        );
        assert!(normal.final_reply().is_some());
    }

    #[test]
    fn a_usage_limit_notice_is_flagged_and_never_an_answer() {
        let mut stream = ReplyStream::default();
        stream.qwen_response_finished(
            b"data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"synthetic notice\",\"phase\":\"answer\",\"status\":\"finished\",\"extra\":{\"update_member\":true,\"recovery_time\":1798321952000}}}]}\n",
        );
        assert!(stream.usage_limited());
        assert!(stream.final_reply().is_none());
        let mut normal = ReplyStream::default();
        normal.qwen_response_finished(
            b"data: {\"choices\":[{\"delta\":{\"phase\":\"answer\",\"content\":\"ok\",\"status\":\"finished\",\"extra\":{\"update_member\":false}}}]}\n",
        );
        assert!(!normal.usage_limited());
        assert!(normal.final_reply().is_some());
    }

    #[test]
    fn conversation_id_is_taken_from_the_reply_stream() {
        let mut stream = ReplyStream::default();
        stream.response_finished(
            b"data: {\"conversation_id\": \"server-thread-9\", \"message\": null}\n\ndata: [DONE]\n\n",
        );
        assert_eq!(stream.conversation_id(), Some("server-thread-9"));
        stream.note_http_status(429);
        assert!(stream.rate_limited());
    }

    #[test]
    fn only_the_qwen_completion_post_is_the_reply_stream() {
        assert!(is_qwen_reply_stream_request(
            "POST",
            &url("https://chat.qwen.ai/api/v2/chat/completions?chat_id=abc")
        ));
        assert!(!is_qwen_reply_stream_request(
            "GET",
            &url("https://chat.qwen.ai/api/v2/chat/completions")
        ));
        assert!(!is_qwen_reply_stream_request(
            "POST",
            &url("https://chat.qwen.ai/api/v2/chats/new")
        ));
        assert!(!is_qwen_reply_stream_request(
            "POST",
            &url("https://chatgpt.com/api/v2/chat/completions")
        ));
    }

    #[test]
    fn the_answer_phase_is_the_reply_and_thinking_is_never_included() {
        let mut stream = ReplyStream::default();
        stream.request_started();
        assert!(stream.pending());
        stream.qwen_response_finished(STREAM.as_bytes());
        assert!(!stream.pending());
        assert!(stream.done());
        let (_, text) = stream.final_reply().unwrap();
        assert_eq!(text, "Hello, **world**");
        assert!(!text.contains("private thought"));
        assert!(!stream.blocked());
    }

    #[test]
    fn an_unfinished_answer_is_not_final() {
        let mut stream = ReplyStream::default();
        let cut = STREAM.rsplit_once("data:").unwrap().0;
        stream.qwen_response_finished(cut.as_bytes());
        assert!(!stream.done());
        assert!(stream.final_reply().is_none());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(stream: &mut ReplyStream, events: &[&str]) {
        let body: String = events
            .iter()
            .map(|event| format!("event: delta\ndata: {event}\n\n"))
            .collect();
        stream.request_started();
        stream.response_finished(body.as_bytes());
    }

    const ASSISTANT_FINAL: &str = r##"{"v":{"message":{"id":"m-final","author":{"role":"assistant"},"recipient":"all","channel":"final","content":{"content_type":"text","parts":["#"]}}},"c":3}"##;

    #[test]
    fn error_code_is_recorded_without_text() {
        let mut stream = ReplyStream::default();
        let body = "data: {\"message\": null, \"conversation_id\": \"c1\", \"error\": \"synthetic private text\", \"error_code\": \"input_too_large\"}\n\ndata: [DONE]\n\n";
        stream.response_finished(body.as_bytes());

        assert_eq!(stream.error_code(), Some("input_too_large"));
        assert_eq!(stream.final_reply(), None);
    }

    #[test]
    fn error_frame_without_code_marks_the_turn_blocked() {
        // #2081: the block frame has a notice and a null error_code.
        let mut stream = ReplyStream::default();
        let body = "event: delta_encoding\ndata: \"v1\"\n\ndata: {\"conversation_id\": \"c1\", \"error\": \"synthetic notice\", \"error_code\": null, \"message\": null}\n\ndata: [DONE]\n\n";
        stream.response_finished(body.as_bytes());

        assert!(stream.blocked());
        assert_eq!(stream.error_code(), None);
        assert!(!format!("{stream:?}").contains("synthetic notice"));
    }

    #[test]
    fn empty_or_null_error_does_not_block() {
        for frame in [
            r#"{"error": null}"#,
            r#"{"error": "  "}"#,
            r#"{"error": {"x": 1}}"#,
        ] {
            let mut stream = ReplyStream::default();
            stream.response_finished(format!("data: {frame}\n\ndata: [DONE]\n\n").as_bytes());
            assert!(!stream.blocked(), "{frame}");
        }
    }

    #[test]
    fn null_error_code_is_ignored() {
        let mut stream = ReplyStream::default();
        let body = "data: {\"message\": null, \"conversation_id\": \"c1\", \"error_code\": null}\n\ndata: [DONE]\n\n";
        stream.response_finished(body.as_bytes());

        assert_eq!(stream.error_code(), None);
    }

    #[test]
    fn odd_error_code_becomes_other() {
        let mut stream = ReplyStream::default();
        let body = "data: {\"message\": null, \"conversation_id\": \"c1\", \"error_code\": \"bad code with spaces\"}\n\ndata: [DONE]\n\n";
        stream.response_finished(body.as_bytes());

        assert_eq!(stream.error_code(), Some("other"));
    }

    #[test]
    fn decodes_append_patch_and_bare_continuations_across_resumes() {
        let mut stream = ReplyStream::default();
        feed(
            &mut stream,
            &[
                "\"v1\"",
                r#"{"v":{"message":{"id":"m-user","author":{"role":"user"},"recipient":"all","content":{"content_type":"text","parts":["question"]}}}}"#,
                r#"{"v":{"message":{"id":"m-tool","author":{"role":"assistant"},"recipient":"api_tool.call_tool","content":{"content_type":"code","parts":[]}}}}"#,
                ASSISTANT_FINAL,
                r#"{"o":"patch","v":[{"p":"/message/content/parts/0","o":"append","v":" Title\n\n"},{"p":"/message/metadata/x","o":"replace","v":1}]}"#,
                r#"{"v":[{"p":"/message/content/parts/0","o":"append","v":"First "}]}"#,
                r#"{"v":"line"}"#,
            ],
        );
        // The first body was cut before [DONE]: still pending an answer.
        assert!(!stream.done());
        assert_eq!(stream.final_reply(), None);
        feed(
            &mut stream,
            &[
                r#"{"p":"/message/content/parts/0","o":"append","v":" continues."}"#,
                r#"{"type":"message_stream_complete"}"#,
            ],
        );
        assert!(stream.done() && !stream.pending());
        assert_eq!(
            stream.final_reply(),
            Some((
                "m-final".to_owned(),
                "# Title\n\nFirst line continues.".to_owned()
            ))
        );
    }

    #[test]
    fn provider_tool_calls_are_counted_once_per_message_by_safe_name() {
        let mut stream = ReplyStream::default();
        feed(
            &mut stream,
            &[
                r#"{"v":{"message":{"id":"u","author":{"role":"user"},"recipient":"all","content":{"content_type":"text","parts":["q"]}}}}"#,
                r#"{"v":{"message":{"id":"e1","author":{"role":"assistant"},"recipient":"functions.exec","channel":"commentary","content":{"content_type":"text","parts":[""]}}}}"#,
                r#"{"v":{"message":{"id":"e1","author":{"role":"assistant"},"recipient":"functions.exec","channel":"commentary","content":{"content_type":"text","parts":["ls"]}}}}"#,
                r#"{"v":{"message":{"id":"r1","author":{"role":"tool","name":"functions.exec"},"recipient":"all","content":{"content_type":"text","parts":[""]}}}}"#,
                r#"{"v":{"message":{"id":"e2","author":{"role":"assistant"},"recipient":"all","content":{"content_type":"text","parts":[""]}}}}"#,
                r#"{"p":"/message/recipient","o":"replace","v":"api_tool.call_tool"}"#,
                r#"{"v":{"message":{"id":"e3","author":{"role":"assistant"},"recipient":"weird tool/name","content":{"content_type":"text","parts":[""]}}}}"#,
                ASSISTANT_FINAL,
            ],
        );
        assert_eq!(
            stream.provider_tool_calls(),
            vec![
                ("api_tool.call_tool".to_owned(), 1),
                ("functions.exec".to_owned(), 1),
                ("other".to_owned(), 1),
            ]
        );
    }

    #[test]
    fn commentary_and_tool_messages_are_not_the_answer() {
        let mut stream = ReplyStream::default();
        feed(
            &mut stream,
            &[
                r#"{"v":{"message":{"id":"c","author":{"role":"assistant"},"recipient":"all","channel":"commentary","content":{"content_type":"text","parts":["narration"]}}}}"#,
                r#"{"v":{"message":{"id":"t","author":{"role":"tool"},"recipient":"all","content":{"content_type":"text","parts":["tool output"]}}}}"#,
            ],
        );
        stream.response_finished(b"data: [DONE]\n\n");
        assert_eq!(stream.final_reply(), None);
    }

    #[test]
    fn final_fragments_concatenate_and_dil_tags_become_markdown() {
        let mut stream = ReplyStream::default();
        feed(
            &mut stream,
            &[
                r#"{"v":{"message":{"id":"a","author":{"role":"assistant"},"recipient":"all","channel":"final","content":{"content_type":"text","parts":["Intro\n\n<box background=\"surface-secondary\" padding={2}>\n    **Step**\n\n    <text color=\"secondary\" size=\"xs\">Detail</text>\n"]}}}}"#,
                r#"{"v":{"message":{"id":"b","author":{"role":"assistant"},"recipient":"all","channel":"final","content":{"content_type":"text","parts":["</box>\n\n```rust\n    let x = 1;\n```\nSee <https://example.com>."]}}}}"#,
                "[DONE]",
            ],
        );
        let (id, text) = stream.final_reply().expect("answer");
        assert_eq!(id, "a");
        assert_eq!(
            text,
            "Intro\n\n**Step**\n\nDetail\n\n```rust\n    let x = 1;\n```\nSee <https://example.com>."
        );
    }

    /// Live shape 2026-12-21: after its own tool use, ChatGPT streams the
    /// parts (10, 13) and the combined answer (11) at the same time.
    #[test]
    fn interleaved_parts_are_not_added_to_the_combined_answer() {
        let mut stream = ReplyStream::default();
        feed(
            &mut stream,
            &[
                r#"{"v":{"message":{"id":"part-1","author":{"role":"assistant"},"recipient":"all","channel":"final","content":{"content_type":"text","parts":["The"]},"metadata":{}}},"c":10}"#,
                r#"{"v":{"message":{"id":"whole","author":{"role":"assistant"},"recipient":"all","channel":"final","content":{"content_type":"text","parts":["The"]},"metadata":{"source_message_ids":["part-1"]}}},"c":11}"#,
                r#"{"p":"/message/content/parts/0","o":"append","v":" bug.\n\n","c":10}"#,
                r#"{"p":"","o":"patch","v":[{"p":"/message/content/parts/0","o":"append","v":" bug.\n\n"}],"c":11}"#,
                r#"{"v":{"message":{"id":"part-2","author":{"role":"assistant"},"recipient":"all","channel":"final","content":{"content_type":"text","parts":["```"]},"metadata":{}}},"c":13}"#,
                r#"{"v":[{"p":"/message/content/parts/0","o":"append","v":"```"},{"p":"/message/metadata/source_message_ids","o":"append","v":["part-2"]}],"c":11}"#,
                r#"{"p":"/message/content/parts/0","o":"append","v":"x\n1\n```","c":13}"#,
                r#"{"p":"","o":"patch","v":[{"p":"/message/content/parts/0","o":"append","v":"x\n1\n```"}],"c":11}"#,
                r#"{"p":"","o":"patch","v":[{"p":"/message/status","o":"replace","v":"finished_successfully"}]}"#,
                "[DONE]",
            ],
        );
        assert_eq!(
            stream.final_reply(),
            Some(("whole".to_owned(), "The bug.\n\n```x\n1\n```".to_owned()))
        );
    }

    #[test]
    fn ordinary_answers_with_tag_like_text_are_unchanged() {
        for text in [
            "Use `Option<str>` or Vec<u8>.\n\n- one\n  - nested <div class=\"x\">\n",
            "<div>\n  <p>hi</p>\n</div>",
            "```html\n<box padding={2}>\n  <text>x</text>\n</box>\n```",
        ] {
            assert_eq!(dil_markup_to_markdown(text), text);
        }
    }

    #[test]
    fn layout_tags_are_removed_without_flattening_lists_or_code() {
        let text = "<badge color=\"success\"><icon name=\"check\" size=\"xs\" inline/> Passed</badge>\n\n- one\n    - nested `<badge>`\n\n<box border gap={3}>\n    **Core**\n    - a\n        - b\n    ```py\n    if x:\n        y\n    ```\n</box>\n<escape>{\"a\": 1}</escape>";
        assert_eq!(
            dil_markup_to_markdown(text),
            "Passed\n\n- one\n    - nested `<badge>`\n\n**Core**\n- a\n    - b\n```py\nif x:\n    y\n```\n\n{\"a\": 1}"
        );
        // Live shapes: two-space indentation, and verbatim <escape> content.
        assert_eq!(
            dil_markup_to_markdown("<box>\n  - a\n    - b\n</box>"),
            "- a\n  - b"
        );
        assert_eq!(
            dil_markup_to_markdown("<escape>{\n  \"a\": 1\n}</escape>"),
            "{\n  \"a\": 1\n}"
        );
        assert_eq!(
            dil_markup_to_markdown(
                "<escape>```tool_call\n{\"newString\":\"<text>\"}\n```</escape>"
            ),
            "```tool_call\n{\"newString\":\"<text>\"}\n```"
        );
    }

    #[test]
    fn only_reply_stream_endpoints_are_observed() {
        let url = |path: &str| url::Url::parse(&format!("https://chatgpt.com{path}")).unwrap();
        assert!(is_reply_stream_request(
            "POST",
            &url("/backend-api/f/conversation")
        ));
        assert!(is_reply_stream_request(
            "post",
            &url("/backend-api/f/conversation/resume")
        ));
        assert!(!is_reply_stream_request(
            "POST",
            &url("/backend-api/f/conversation/prepare")
        ));
        assert!(!is_reply_stream_request(
            "GET",
            &url("/backend-api/f/conversation")
        ));
        let other = url::Url::parse("https://example.com/backend-api/f/conversation").unwrap();
        assert!(!is_reply_stream_request("POST", &other));
    }
}
